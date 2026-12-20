//! Type changes that replace a column: the structure run starts a migration instead of dropping
//! and adding, and the list is served with the old column until the switch.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::{
    Site, StoppableServer, TestServer, TestUser, spawn_server, spawn_server_config_without_workers,
};
use records::MigrationState;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::lists::migrate::{self, CopyPause, advance, step};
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

// ---- the engine: copy, dual writes, switch and drop ----

fn currency_kind() -> Value {
    json!({ "kind": "currency", "code": "EUR", "decimals": 2 })
}

/// A list of invoices whose "Amount" is text, with the currency column that will replace it.
struct World {
    root: TestUser,
    list: Uuid,
    content_type: Uuid,
    old: Uuid,
    new: Uuid,
    items: Vec<Uuid>,
}

/// `count` amounts: "1", "2", ... with "n/a" at the given places.
fn texts(count: usize, bad: &[usize]) -> Vec<String> {
    (0..count)
        .map(|i| {
            if bad.contains(&i) {
                "n/a".to_owned()
            } else {
                (i + 1).to_string()
            }
        })
        .collect()
}

async fn world(server: &Site, amounts: &[String]) -> World {
    let root = server.admin("Root").await;
    let site = make_site(server, &root).await;
    let values: Vec<Value> = amounts.iter().map(|amount| json!(amount)).collect();
    kind_world(server, root, &site, text_kind(), currency_kind(), values).await
}

async fn make_site(server: &Site, root: &TestUser) -> String {
    let (status, site) = call(
        server,
        root,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Finance" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    site["id"].as_str().unwrap().to_owned()
}

/// A type with these columns and a list of it; returns the type and the list.
async fn make_list(
    server: &Site,
    root: &TestUser,
    site: &str,
    name: &str,
    columns: &[Uuid],
) -> (Uuid, Uuid) {
    let content_type = Uuid::new_v4();
    let fields: Vec<Value> = columns.iter().map(|column| field(*column)).collect();
    let (status, body) = call(
        server,
        root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type,
            "name": name,
            "description": "",
            "parent": null,
            "fields": fields,
            "groups": [],
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, list) = call(
        server,
        root,
        Method::POST,
        &format!("/api/sites/{site}/lists"),
        Some(json!({ "name": name, "type": content_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    (
        content_type,
        Uuid::parse_str(list["id"].as_str().unwrap()).unwrap(),
    )
}

/// A list whose one column is `old_kind`, with an item for each of `values` (a JSON value for the
/// column), and the column of `new_kind` that will replace it.
async fn kind_world(
    server: &Site,
    root: TestUser,
    site: &str,
    old_kind: Value,
    new_kind: Value,
    values: Vec<Value>,
) -> World {
    let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(server, &root, old, "Amount", old_kind).await;
    new_column(server, &root, new, "Amount (new)", new_kind).await;
    let (content_type, list) = make_list(server, &root, site, "Invoices", &[old]).await;
    let mut items = Vec::new();
    for value in values {
        let (status, saved) = call(
            server,
            &root,
            Method::POST,
            &format!("/api/lists/{list}/items"),
            Some(json!({ "values": { (old.to_string()): value }, "groups": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        items.push(Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap());
    }
    World {
        root,
        list,
        content_type,
        old,
        new,
        items,
    }
}
/// Replaces the text column by the currency column in the type (type version 1 to 2).
async fn replace(server: &Site, w: &World) {
    let (status, body) = put_type(
        server,
        &w.root,
        w.content_type,
        1,
        &[w.new],
        json!([{ "old": w.old, "new": w.new }]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Saves a new text amount for an item through the API; returns the status and the answer.
async fn save_amount(
    server: &Site,
    w: &World,
    item: Option<Uuid>,
    amount: &str,
) -> (StatusCode, Value) {
    let values = json!({ (w.old.to_string()): amount });
    match item {
        None => {
            call(
                server,
                &w.root,
                Method::POST,
                &format!("/api/lists/{}/items", w.list),
                Some(json!({ "values": values, "groups": {} })),
            )
            .await
        }
        Some(item) => {
            let path = format!("/api/lists/{}/items/{item}", w.list);
            let (status, current) = call(server, &w.root, Method::GET, &path, None).await;
            assert_eq!(status, StatusCode::OK, "{current}");
            call(
                server,
                &w.root,
                Method::PUT,
                &path,
                Some(json!({
                    "version": current["version"],
                    "values": values,
                    "groups": {},
                })),
            )
            .await
        }
    }
}

/// The migration of the list: state, copied, unconverted, total and error.
async fn migration(server: &Site, list: Uuid) -> (String, i64, i64, i64, Option<String>) {
    sqlx::query_as(
        "select state, copied, unconverted, total, error from list_migrations \
         where list_id = $1 order by created_at desc limit 1",
    )
    .bind(list)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap()
}

async fn item_table(server: &Site, list: Uuid) -> String {
    let table_no: i32 = sqlx::query_scalar("select table_no from lists where id = $1")
        .bind(list)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    format!("lt_{table_no}")
}

/// The physical column a column is mapped to, if it is mapped.
async fn physical(server: &Site, list: Uuid, column: Uuid) -> Option<String> {
    sqlx::query_scalar("select physical from list_column_map where list_id = $1 and column_id = $2")
        .bind(list)
        .bind(column)
        .fetch_optional(server.records_db().test_pool())
        .await
        .unwrap()
}

async fn column_values(
    server: &Site,
    table: &str,
    physical: &str,
) -> BTreeMap<Uuid, Option<String>> {
    let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select id, {physical}::text from {table}"
    )))
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap();
    rows.into_iter().collect()
}

/// `(item, column, reason, old value)` of every flag of the list, by item.
async fn flags(server: &Site, list: Uuid) -> Vec<(Uuid, Uuid, String, Option<Value>)> {
    sqlx::query_as(
        "select item_id, column_id, reason, old_value from list_item_flags \
         where list_id = $1 order by item_id, column_id",
    )
    .bind(list)
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap()
}

async fn table_columns(server: &Site, table: &str) -> Vec<String> {
    sqlx::query_scalar(
        "select column_name::text from information_schema.columns \
         where table_schema = current_schema() and table_name = $1 order by column_name",
    )
    .bind(table)
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap()
}

async fn marked(server: &Site, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select count(*) from {table} where unconverted"
    )))
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap()
}

async fn events(server: &Site, kind: &str) -> Vec<Value> {
    sqlx::query_scalar("select detail from events where kind = $1 order by id")
        .bind(kind)
        .fetch_all(server.records_db().test_pool())
        .await
        .unwrap()
}

/// Runs the migration to its end, a step at a time.
async fn finish(state: &AppState) {
    for _ in 0..2000 {
        if !advance(state).await.unwrap() {
            return;
        }
    }
    panic!("the migration never stopped working");
}

fn list_tip(server: &TestServer, list: Uuid) -> Option<String> {
    server
        .store()
        .list_tip(list)
        .unwrap()
        .map(|tip| tip.to_string())
}

#[tokio::test]
async fn text_to_currency_copies_converts_and_flags() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 50).await;
    let bad = [10, 80, 150];
    let w = world(&server, &texts(200, &bad)).await;
    let state = server.app_state().await;
    let old_physical = physical(&server, w.list, w.old).await.unwrap();
    let table = item_table(&server, w.list).await;
    let tip_before = list_tip(&server, w.list);
    replace(&server, &w).await;
    assert_eq!(migration(&server, w.list).await.0, "copying");

    finish(&state).await;

    let (state_name, copied, unconverted, total, error) = migration(&server, w.list).await;
    assert_eq!(
        (state_name.as_str(), copied, unconverted, total, error),
        ("done", 200, 3, 200, None)
    );
    // The map names the new column; the old physical column is gone.
    let new_physical = physical(&server, w.list, w.new)
        .await
        .expect("new is mapped");
    assert_eq!(physical(&server, w.list, w.old).await, None);
    let columns = table_columns(&server, &table).await;
    assert!(columns.contains(&new_physical), "{columns:?}");
    assert!(!columns.contains(&old_physical), "{columns:?}");
    // Values converted; the three that are not numbers are empty.
    let values = column_values(&server, &table, &new_physical).await;
    assert_eq!(values.len(), 200);
    for (index, item) in w.items.iter().enumerate() {
        let expected = (!bad.contains(&index)).then(|| format!("{}.0000", index + 1));
        assert_eq!(values[item], expected, "item {index}");
    }
    // Three flags hold the old values, and the rows are marked.
    let found = flags(&server, w.list).await;
    assert_eq!(found.len(), 3, "{found:?}");
    let mut flagged: Vec<Uuid> = bad.iter().map(|index| w.items[*index]).collect();
    flagged.sort();
    assert_eq!(found.iter().map(|flag| flag.0).collect::<Vec<_>>(), flagged);
    for (_, column, reason, old) in &found {
        assert_eq!((*column, reason.as_str()), (w.new, "unconverted"));
        assert_eq!(*old, Some(json!("n/a")));
    }
    assert_eq!(marked(&server, &table).await, 3);
    // Nothing was written to Git.
    assert_eq!(list_tip(&server, w.list), tip_before);
    // A flagged item shows the new column empty; a good one shows its converted value.
    let (status, body) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{}", w.list, w.items[bad[0]]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["item"]["values"][w.new.to_string()].is_null(),
        "{body}"
    );
    let (status, page) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let shown = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == w.items[199].to_string())
        .unwrap();
    assert_eq!(shown["values"][w.new.to_string()], "200.00", "{page}");
    // The event names ids and counts only.
    assert_eq!(
        events(&server, "list.migration.finished").await,
        vec![json!({
            "list": w.list,
            "column": w.new,
            "copied": 200,
            "unconverted": 3,
        })]
    );
}

#[tokio::test]
async fn served_with_new_column_after_switch() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = world(&server, &texts(12, &[])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    let list_path = format!("/api/lists/{}", w.list);
    let shown_column = |body: &Value| body["resolved"]["root"]["fields"][0]["column"]["id"].clone();
    let (_, before) = call(&server, &w.root, Method::GET, &list_path, None).await;
    assert_eq!(shown_column(&before), json!(w.old), "{before}");

    finish(&state).await;

    // No restart: the same running server now serves the new column.
    let (status, after) = call(&server, &w.root, Method::GET, &list_path, None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(shown_column(&after), json!(w.new), "{after}");
    let (status, ty) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/types/{}", w.content_type),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ty}");
    assert_eq!(ty["record"]["fields"][0]["column"], json!(w.new), "{ty}");
    let (status, page) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let shown = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == w.items[6].to_string())
        .unwrap();
    assert_eq!(shown["values"][w.new.to_string()], "7.00", "{page}");
    // A save after the switch goes to the new column only.
    let (status, saved) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(json!({ "values": { (w.new.to_string()): "42.5" }, "groups": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    let table = item_table(&server, w.list).await;
    let new_physical = physical(&server, w.list, w.new).await.unwrap();
    let values = column_values(&server, &table, &new_physical).await;
    let created = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(values[&created].as_deref(), Some("42.5000"));
}

#[tokio::test]
async fn save_during_copy_is_not_overwritten() {
    let pause = CopyPause::new();
    let hook = pause.clone();
    let server = spawn_server_config_without_workers(move |c| {
        c.list_migration.copy_batch = 50;
        c.list_migration.after_read = Some(hook);
    })
    .await;
    let w = world(&server, &texts(60, &[])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    // The smallest id is in the first batch, which the copy reads first.
    let item = *w.items.iter().min().unwrap();

    let copying = {
        let state = state.clone();
        tokio::spawn(async move { advance(&state).await })
    };
    tokio::time::timeout(Duration::from_secs(20), pause.reached())
        .await
        .expect("the copy read its first batch");
    // The batch is read (with the old value) and not yet written: save the item now.
    let (status, saved) = save_amount(&server, &w, Some(item), "999").await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    pause.release();
    assert!(copying.await.unwrap().unwrap());
    finish(&state).await;

    let (state_name, copied, _, total, _) = migration(&server, w.list).await;
    assert_eq!((state_name.as_str(), copied, total), ("done", 60, 60));
    let table = item_table(&server, w.list).await;
    let new_physical = physical(&server, w.list, w.new).await.unwrap();
    let values = column_values(&server, &table, &new_physical).await;
    assert_eq!(values[&item].as_deref(), Some("999.0000"), "the save wins");
    let index = w.items.iter().position(|id| *id != item).unwrap();
    assert_eq!(
        values[&w.items[index]].as_deref(),
        Some(format!("{}.0000", index + 1).as_str())
    );
}

#[tokio::test]
async fn dual_write_flags_a_bad_value() {
    let server = spawn_server_config_without_workers(|_| {}).await;
    let w = world(&server, &texts(3, &[])).await;
    replace(&server, &w).await;
    let table = item_table(&server, w.list).await;
    let target: String =
        sqlx::query_scalar("select target ->> 'physical' from list_migrations where list_id = $1")
            .bind(w.list)
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap();
    let old_physical = physical(&server, w.list, w.old).await.unwrap();
    let item = w.items[0];

    // A value that will not convert: both columns are written, the new one empty, and flagged.
    let (status, saved) = save_amount(&server, &w, Some(item), "n/a").await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        column_values(&server, &table, &old_physical).await[&item].as_deref(),
        Some("n/a")
    );
    assert_eq!(column_values(&server, &table, &target).await[&item], None);
    assert_eq!(
        flags(&server, w.list).await,
        vec![(item, w.new, "unconverted".to_owned(), Some(json!("n/a")))]
    );
    assert_eq!(marked(&server, &table).await, 1);

    // A value that converts clears the flag and fills the new column.
    let (status, saved) = save_amount(&server, &w, Some(item), "5").await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        column_values(&server, &table, &target).await[&item].as_deref(),
        Some("5.0000")
    );
    assert!(flags(&server, w.list).await.is_empty());
    assert_eq!(marked(&server, &table).await, 0);

    // A new item is written to both columns too.
    let (status, created) = save_amount(&server, &w, None, "12.5").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let created = Uuid::parse_str(created["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        column_values(&server, &table, &target).await[&created].as_deref(),
        Some("12.5000")
    );
}

#[tokio::test]
async fn migration_resumes_after_restart() {
    let data = tempfile::tempdir().unwrap();
    let db = records::test_support::TestDb::create().await;
    let settings = |c: &mut server::Config| c.list_migration.copy_batch = 10;
    let mut first = StoppableServer::start(data.path(), &db, settings);
    let amounts = texts(150, &[3]);
    let w = world(&first, &amounts).await;
    replace(&first, &w).await;

    // The worker starts copying; stop the server part of the way through.
    let started = tokio::time::Instant::now();
    loop {
        let (_, copied, _, _, _) = migration(&first, w.list).await;
        if copied > 0 {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "no copying");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    first.stop();
    let (state_name, copied, _, total, _) = migration(&first, w.list).await;
    assert_eq!(state_name, "copying", "stopped before the end");
    assert!(copied > 0 && copied < total, "{copied} of {total}");

    let second = StoppableServer::start(data.path(), &db, settings);
    let state = second.app_state().await;
    let started = tokio::time::Instant::now();
    loop {
        advance(&state).await.unwrap();
        if migration(&second, w.list).await.0 == "done" {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "never finished"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (_, copied, unconverted, total, _) = migration(&second, w.list).await;
    assert_eq!((copied, unconverted, total), (150, 1, 150));
    let table = item_table(&second, w.list).await;
    let new_physical = physical(&second, w.list, w.new).await.unwrap();
    let values = column_values(&second, &table, &new_physical).await;
    for (index, item) in w.items.iter().enumerate() {
        let expected = (index != 3).then(|| format!("{}.0000", index + 1));
        assert_eq!(values[item], expected, "item {index}");
    }
}

#[tokio::test]
async fn rebuild_after_switch_matches() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 50).await;
    let w = world(&server, &texts(80, &[5, 60])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    finish(&state).await;
    let table = item_table(&server, w.list).await;
    let before_physical = physical(&server, w.list, w.new).await.unwrap();
    let before_values = column_values(&server, &table, &before_physical).await;
    let before_flags = flags(&server, w.list).await;
    assert_eq!(before_flags.len(), 2);

    // Lose the item table, and rebuild it from Git.
    sqlx::query(sqlx::AssertSqlSafe(format!("drop table {table} cascade")))
        .execute(server.records_db().test_pool())
        .await
        .unwrap();
    server::lists::reconcile::repair_list(&state, w.list)
        .await
        .unwrap();

    let table = item_table(&server, w.list).await;
    let after_physical = physical(&server, w.list, w.new).await.unwrap();
    assert_eq!(
        column_values(&server, &table, &after_physical).await,
        before_values
    );
    assert_eq!(flags(&server, w.list).await, before_flags);
    assert_eq!(marked(&server, &table).await, 2);
}

#[tokio::test]
async fn failed_migration_leaves_list_usable() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = world(&server, &texts(12, &[])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    // Break the target: its physical column goes missing.
    let table = item_table(&server, w.list).await;
    let target: String =
        sqlx::query_scalar("select target ->> 'physical' from list_migrations where list_id = $1")
            .bind(w.list)
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "alter table {table} drop column {target}"
    )))
    .execute(server.records_db().test_pool())
    .await
    .unwrap();

    finish(&state).await;

    let (state_name, _, _, _, error) = migration(&server, w.list).await;
    assert_eq!(state_name, "failed");
    assert!(error.is_some_and(|error| !error.is_empty()));
    assert_eq!(
        events(&server, "list.migration.failed").await,
        vec![json!({ "list": w.list, "column": w.new })]
    );
    // The list still serves the old column, and saves still work.
    let (status, shown) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        shown["resolved"]["root"]["fields"][0]["column"]["id"],
        json!(w.old),
        "{shown}"
    );
    let (status, saved) = save_amount(&server, &w, Some(w.items[0]), "88").await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (status, created) = save_amount(&server, &w, None, "99").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let old_physical = physical(&server, w.list, w.old).await.unwrap();
    let values = column_values(&server, &table, &old_physical).await;
    assert_eq!(values[&w.items[0]].as_deref(), Some("88"));
}

#[tokio::test]
async fn drop_waits_for_lock() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = world(&server, &texts(8, &[])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    let table = item_table(&server, w.list).await;
    let old_physical = physical(&server, w.list, w.old).await.unwrap();
    for _ in 0..50 {
        let active = state.db().active_migrations(w.list).await.unwrap();
        if step(&state, &active[0]).await.unwrap() == MigrationState::Dropping {
            break;
        }
    }
    assert_eq!(migration(&server, w.list).await.0, "dropping");

    // Someone holds the table: the drop cannot take its lock within two seconds.
    let pool = server.records_db().test_pool().clone();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "lock table {table} in access share mode"
    )))
    .execute(&mut *holder)
    .await
    .unwrap();
    let started = std::time::Instant::now();
    assert!(!advance(&state).await.unwrap(), "no progress while locked");
    assert!(started.elapsed() >= Duration::from_millis(1500));
    assert_eq!(migration(&server, w.list).await.0, "dropping");
    assert!(table_columns(&server, &table).await.contains(&old_physical));

    holder.rollback().await.unwrap();
    assert!(advance(&state).await.unwrap());
    assert_eq!(migration(&server, w.list).await.0, "done");
    assert!(!table_columns(&server, &table).await.contains(&old_physical));
}

/// A migration that is dropping is never failed by the retry window: it keeps trying, and
/// finishes when the lock is free (Ruling 55).
#[tokio::test]
async fn a_drop_put_off_past_the_retry_window_stays_dropping_and_finishes() {
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let installed_clock = Arc::clone(&clock);
    let server = spawn_server_config_without_workers(move |c| {
        c.list_migration.copy_batch = 5;
        c.list_migration.retry_clock = Some(installed_clock);
    })
    .await;
    let w = world(&server, &texts(8, &[])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    let table = item_table(&server, w.list).await;
    let old_physical = physical(&server, w.list, w.old).await.unwrap();
    for _ in 0..50 {
        let active = state.db().active_migrations(w.list).await.unwrap();
        if step(&state, &active[0]).await.unwrap() == MigrationState::Dropping {
            break;
        }
    }
    assert_eq!(migration(&server, w.list).await.0, "dropping");

    let pool = server.records_db().test_pool().clone();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "lock table {table} in access share mode"
    )))
    .execute(&mut *holder)
    .await
    .unwrap();
    // The first put-off, then a clock that has moved past the window, and a put-off again.
    assert!(!advance(&state).await.unwrap(), "no progress while locked");
    clock.fetch_add(
        migrate::RETRY_WINDOW.as_millis() as u64 + 1_000,
        std::sync::atomic::Ordering::SeqCst,
    );
    assert!(!advance(&state).await.unwrap(), "no progress while locked");
    assert!(!advance(&state).await.unwrap(), "no progress while locked");
    let (state_now, _, _, _, error) = migration(&server, w.list).await;
    assert_eq!(state_now, "dropping", "{error:?}");
    assert_eq!(error, None);
    assert!(table_columns(&server, &table).await.contains(&old_physical));

    holder.rollback().await.unwrap();
    assert!(advance(&state).await.unwrap());
    assert_eq!(migration(&server, w.list).await.0, "done");
    assert!(!table_columns(&server, &table).await.contains(&old_physical));
}

/// A list of invoices with an "Amount" (text) and a "Title", the currency column that will replace
/// the amount, and items "n" with title "T n". The amount is read-only in the new type when
/// `read_only`. The kind change is made and has switched.
async fn switched_world(server: &Site, read_only: bool) -> (World, Uuid) {
    let root = server.admin("Root").await;
    let site = make_site(server, &root).await;
    let (old, new, title) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    new_column(server, &root, old, "Amount", text_kind()).await;
    new_column(server, &root, new, "Amount (new)", currency_kind()).await;
    new_column(server, &root, title, "Title", text_kind()).await;
    let (content_type, list) = make_list(server, &root, &site, "Invoices", &[old, title]).await;
    let mut items = Vec::new();
    for n in 1..=2 {
        let (status, saved) = call(
            server,
            &root,
            Method::POST,
            &format!("/api/lists/{list}/items"),
            Some(json!({
                "values": { (old.to_string()): format!("{n}2.5"), (title.to_string()): format!("T {n}") },
                "groups": {},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        items.push(Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap());
    }
    let mut amount = field(new);
    amount["read_only"] = json!(read_only);
    let (status, body) = call(
        server,
        &root,
        Method::PUT,
        &format!("/api/types/{content_type}"),
        Some(json!({
            "version": 1,
            "fields": [amount, field(title)],
            "replaced": [{ "old": old, "new": new }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let w = World {
        root,
        list,
        content_type,
        old,
        new,
        items,
    };
    finish(&server.app_state().await).await;
    assert_eq!(migration(server, list).await.0, "done");
    (w, title)
}

/// The converted amount of an item, as the API reads it, in its table, and in the newest Git
/// version.
async fn amount_everywhere(
    server: &TestServer,
    w: &World,
    item: Uuid,
) -> (Value, Option<String>, Value) {
    let read = get_item_answer(server, w, item).await;
    let table = item_table(server, w.list).await;
    let column = physical(server, w.list, w.new).await.unwrap();
    let stored = column_values(server, &table, &column).await[&item].clone();
    let record = server.store().read_item(w.list, item).unwrap().unwrap();
    let in_git = record
        .values
        .get(&w.new.to_string())
        .cloned()
        .unwrap_or(Value::Null);
    (
        read["item"]["values"][w.new.to_string()].clone(),
        stored,
        in_git,
    )
}

#[tokio::test]
async fn a_patch_of_another_cell_keeps_the_converted_value_of_a_replaced_column() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let (w, title) = switched_world(&server, false).await;
    let (shown, stored, in_git) = amount_everywhere(&server, &w, w.items[0]).await;
    assert_eq!(shown, json!("12.50"));
    assert_eq!(stored.as_deref(), Some("12.5000"));
    assert_eq!(in_git, Value::Null, "Git is not rewritten by the migration");

    // The grid edits the title cell of a row nobody saved since the switch.
    let got = get_item_answer(&server, &w, w.items[0]).await;
    let (status, body) = call(
        &server,
        &w.root,
        Method::PATCH,
        &format!("/api/lists/{}/items/{}", w.list, w.items[0]),
        Some(json!({ "version": got["version"], "values": { (title.to_string()): "Patched" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (shown, stored, in_git) = amount_everywhere(&server, &w, w.items[0]).await;
    assert_eq!(shown, json!("12.50"));
    assert_eq!(stored.as_deref(), Some("12.5000"));
    assert!(!in_git.is_null(), "Git lost the converted amount");
    let read = get_item_answer(&server, &w, w.items[0]).await;
    assert_eq!(read["item"]["values"][title.to_string()], json!("Patched"));
    // The other item, not saved, still reads its converted value.
    let (shown, stored, _) = amount_everywhere(&server, &w, w.items[1]).await;
    assert_eq!(shown, json!("22.50"));
    assert_eq!(stored.as_deref(), Some("22.5000"));
}

#[tokio::test]
async fn a_save_with_a_read_only_replaced_field_keeps_the_converted_value() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let (w, title) = switched_world(&server, true).await;
    let got = get_item_answer(&server, &w, w.items[0]).await;
    let mut values = got["item"]["values"].clone();
    assert_eq!(values[w.new.to_string()], json!("12.50"), "{got}");
    values[title.to_string()] = json!("Whole");
    let (status, body) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{}", w.list, w.items[0]),
        Some(json!({
            "version": got["version"],
            "values": values,
            "groups": got["item"]["groups"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (shown, stored, in_git) = amount_everywhere(&server, &w, w.items[0]).await;
    assert_eq!(shown, json!("12.50"));
    assert_eq!(stored.as_deref(), Some("12.5000"));
    assert!(!in_git.is_null(), "Git lost the converted amount");
    let read = get_item_answer(&server, &w, w.items[0]).await;
    assert_eq!(read["item"]["values"][title.to_string()], json!("Whole"));
}

#[tokio::test]
async fn migration_of_columns_the_type_dropped_is_abandoned() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = world(&server, &texts(8, &[])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    let table = item_table(&server, w.list).await;
    // A migration between two columns that the list's type does not have, with a target column.
    let pool = server.records_db().test_pool().clone();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "alter table {table} add column c_99 numeric"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let stray = Uuid::new_v4();
    sqlx::query(
        "insert into list_migrations \
             (id, list_id, kind, old_id, new_id, rule, source, target, state, total) \
         select $2, list_id, 'column', gen_random_uuid(), gen_random_uuid(), rule, source, \
             jsonb_set(target, '{physical}', '\"c_99\"'), 'copying', 0 \
         from list_migrations where list_id = $1",
    )
    .bind(w.list)
    .bind(stray)
    .execute(&pool)
    .await
    .unwrap();

    advance(&state).await.unwrap();

    let (state_name, error): (String, Option<String>) =
        sqlx::query_as("select state, error from list_migrations where id = $1")
            .bind(stray)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (state_name.as_str(), error.as_deref()),
        ("failed", Some("abandoned"))
    );
    assert!(
        !table_columns(&server, &table)
            .await
            .contains(&"c_99".to_owned())
    );
    // The migration the type does want is not touched.
    let real: String = sqlx::query_scalar("select state from list_migrations where old_id = $1")
        .bind(w.old)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(real, "copying");
    assert_eq!(
        events(&server, "list.migration.failed").await.len(),
        1,
        "the abandoned migration is announced"
    );
}

#[tokio::test]
async fn bin_during_copy_keeps_the_value() {
    let pause = CopyPause::new();
    let hook = pause.clone();
    let server = spawn_server_config_without_workers(move |c| {
        c.list_migration.copy_batch = 50;
        c.list_migration.after_read = Some(hook);
    })
    .await;
    let w = world(&server, &texts(10, &[])).await;
    let state = server.app_state().await;
    let version_of = async |item: Uuid| {
        let (status, body) = call(
            &server,
            &w.root,
            Method::GET,
            &format!("/api/lists/{}/items/{item}", w.list),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["version"].as_str().unwrap().to_owned()
    };
    let (binned_before, binned_during) = (w.items[2], w.items[7]);
    // One item is already in the bin when the migration starts.
    let version = version_of(binned_before).await;
    let (status, body) = call(
        &server,
        &w.root,
        Method::DELETE,
        &format!(
            "/api/lists/{}/items/{binned_before}?version={version}",
            w.list
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    replace(&server, &w).await;

    let copying = {
        let state = state.clone();
        tokio::spawn(async move { advance(&state).await })
    };
    tokio::time::timeout(Duration::from_secs(20), pause.reached())
        .await
        .expect("the copy read its first batch");
    // The batch is read: bin one item and bring the other back from the bin.
    let version = version_of(binned_during).await;
    let (status, body) = call(
        &server,
        &w.root,
        Method::DELETE,
        &format!(
            "/api/lists/{}/items/{binned_during}?version={version}",
            w.list
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{binned_before}/restore", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pause.release();
    assert!(copying.await.unwrap().unwrap());
    finish(&state).await;

    let (state_name, copied, unconverted, total, _) = migration(&server, w.list).await;
    assert_eq!(
        (state_name.as_str(), copied, unconverted, total),
        ("done", 10, 0, 10),
        "no row is counted twice"
    );
    let table = item_table(&server, w.list).await;
    let new_physical = physical(&server, w.list, w.new).await.unwrap();
    let values = column_values(&server, &table, &new_physical).await;
    for (index, item) in w.items.iter().enumerate() {
        assert_eq!(
            values[item].as_deref(),
            Some(format!("{}.0000", index + 1).as_str()),
            "item {index}"
        );
    }
    assert!(flags(&server, w.list).await.is_empty());
    assert_eq!(marked(&server, &table).await, 0);
}

#[tokio::test]
async fn person_one_to_several_copies_value_and_shown_text() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let root = server.admin("Root").await;
    let site = make_site(&server, &root).await;
    let me = json!({ "id": root.id.0 });
    let w = kind_world(
        &server,
        root,
        &site,
        json!({ "kind": "person", "multiple": false, "groups": false }),
        json!({ "kind": "person", "multiple": true, "groups": false }),
        vec![me.clone(), Value::Null, me.clone(), me],
    )
    .await;
    let state = server.app_state().await;
    replace(&server, &w).await;

    finish(&state).await;

    let (state_name, copied, unconverted, _, error) = migration(&server, w.list).await;
    assert_eq!(
        (state_name.as_str(), copied, unconverted, error),
        ("done", 4, 0, None)
    );
    let table = item_table(&server, w.list).await;
    let new_physical = physical(&server, w.list, w.new).await.unwrap();
    let values = column_values(&server, &table, &new_physical).await;
    let shown = column_values(&server, &table, &format!("{new_physical}_shown")).await;
    for (index, item) in w.items.iter().enumerate() {
        if index == 1 {
            assert_eq!(values[item], None);
            assert_eq!(shown[item], None);
            continue;
        }
        assert_eq!(
            values[item].as_deref(),
            Some(format!("{{{}}}", w.root.id.0).as_str())
        );
        let names: Vec<String> = serde_json::from_str(shown[item].as_deref().unwrap()).unwrap();
        assert_eq!(names.len(), 1);
        assert!(!names[0].is_empty());
    }
    // The list serves the new column, as several people.
    let (status, body) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{}", w.list, w.items[0]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let people = body["item"]["values"][w.new.to_string()]
        .as_array()
        .unwrap();
    assert_eq!(people.len(), 1, "{body}");
    assert_eq!(people[0]["id"], json!(w.root.id.0));
    assert_eq!(people[0]["name"], json!(names_of(&shown[&w.items[0]])[0]));
}

fn names_of(shown: &Option<String>) -> Vec<String> {
    serde_json::from_str(shown.as_deref().unwrap()).unwrap()
}

#[tokio::test]
async fn lookup_to_text_copies_the_shown_text() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let root = server.admin("Root").await;
    let site = make_site(&server, &root).await;
    let title = Uuid::new_v4();
    new_column(&server, &root, title, "Title", text_kind()).await;
    let (_, target_list) = make_list(&server, &root, &site, "Targets", &[title]).await;
    let mut targets = Vec::new();
    for name in ["Desk", "Chair"] {
        let (status, saved) = call(
            &server,
            &root,
            Method::POST,
            &format!("/api/lists/{target_list}/items"),
            Some(json!({ "values": { (title.to_string()): name }, "groups": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        targets.push(json!({
            "id": saved["item"]["id"],
            "list": target_list,
        }));
    }
    let w = kind_world(
        &server,
        root,
        &site,
        json!({ "kind": "lookup", "list": target_list, "shown": title }),
        text_kind(),
        vec![targets[0].clone(), Value::Null, targets[1].clone()],
    )
    .await;
    let state = server.app_state().await;
    replace(&server, &w).await;

    finish(&state).await;

    let (state_name, copied, unconverted, _, error) = migration(&server, w.list).await;
    assert_eq!(
        (state_name.as_str(), copied, unconverted, error),
        ("done", 3, 0, None)
    );
    let table = item_table(&server, w.list).await;
    let new_physical = physical(&server, w.list, w.new).await.unwrap();
    let values = column_values(&server, &table, &new_physical).await;
    assert_eq!(values[&w.items[0]].as_deref(), Some("Desk"));
    assert_eq!(values[&w.items[1]], None);
    assert_eq!(values[&w.items[2]].as_deref(), Some("Chair"));
    // The old column and its shown-text pair are gone.
    let columns = table_columns(&server, &table).await;
    assert!(
        !columns.iter().any(|name| name.ends_with("_shown")),
        "{columns:?}"
    );
}

#[tokio::test]
async fn failure_is_announced_even_when_the_index_cannot_be_dropped() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = world(&server, &texts(6, &[])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    let pool = server.records_db().test_pool().clone();
    let table = item_table(&server, w.list).await;
    let target: String =
        sqlx::query_scalar("select target ->> 'physical' from list_migrations where list_id = $1")
            .bind(w.list)
            .fetch_one(&pool)
            .await
            .unwrap();
    // An index on the new column, as an index step would have made it.
    let index = format!("{table}_{target}_ix");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create index {index} on {table} ({target})"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let index_count = async || -> i64 {
        sqlx::query_scalar("select count(*) from pg_indexes where indexname = $1")
            .bind(&index)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    // The migration is going to fail (its rule cannot be read), and the table is locked so the
    // index cannot be dropped at that time.
    sqlx::query("update list_migrations set rule = '{\"nothing\": 1}' where list_id = $1")
        .bind(w.list)
        .execute(&pool)
        .await
        .unwrap();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "lock table {table} in access exclusive mode"
    )))
    .execute(&mut *holder)
    .await
    .unwrap();

    advance(&state).await.unwrap();

    assert_eq!(migration(&server, w.list).await.0, "failed");
    assert_eq!(
        events(&server, "list.migration.failed").await,
        vec![json!({ "list": w.list, "column": w.new })],
        "announced although the index stayed"
    );
    assert_eq!(index_count().await, 1);

    // Once the lock is gone, a later tick drops it.
    holder.rollback().await.unwrap();
    advance(&state).await.unwrap();
    assert_eq!(index_count().await, 0);
    assert_eq!(events(&server, "list.migration.failed").await.len(), 1);
}

// ---- Required and unique on the items a column already holds ----

fn ruled_field(column: Uuid, required: bool, unique: bool) -> Value {
    json!({
        "column": column,
        "required": required,
        "hidden": false,
        "default": null,
        "read_only": false,
        "indexed": false,
        "unique": unique,
    })
}

/// Puts the type (at `version`) with the world's column required and/or unique.
async fn set_rules(server: &Site, w: &World, version: u32, required: bool, unique: bool) {
    let (status, body) = call(
        server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": version,
            "fields": [ruled_field(w.old, required, unique)],
            "replaced": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Saves a value of the world's column: a new item, or an existing one.
async fn save_value(
    server: &Site,
    w: &World,
    item: Option<Uuid>,
    value: Value,
) -> (StatusCode, Value) {
    let values = json!({ (w.old.to_string()): value });
    match item {
        None => {
            call(
                server,
                &w.root,
                Method::POST,
                &format!("/api/lists/{}/items", w.list),
                Some(json!({ "values": values, "groups": {} })),
            )
            .await
        }
        Some(item) => {
            let path = format!("/api/lists/{}/items/{item}", w.list);
            let (status, current) = call(server, &w.root, Method::GET, &path, None).await;
            assert_eq!(status, StatusCode::OK, "{current}");
            call(
                server,
                &w.root,
                Method::PUT,
                &path,
                Some(json!({
                    "version": current["version"],
                    "values": values,
                    "groups": {},
                })),
            )
            .await
        }
    }
}

/// `(rule, state)` of the list's rule migrations, oldest first.
async fn rule_rows(server: &Site, list: Uuid) -> Vec<(String, String)> {
    sqlx::query_as(
        "select rule ->> 'rule_kind', state from list_migrations \
         where list_id = $1 and kind = 'rule' order by created_at, id",
    )
    .bind(list)
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap()
}

async fn index_exists(server: &Site, name: &str) -> bool {
    sqlx::query_scalar(
        "select count(*) > 0 from pg_indexes \
         where schemaname = current_schema() and indexname = $1",
    )
    .bind(name)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap()
}

/// A list of text amounts, `None` for the ones left empty.
async fn amounts_world(server: &Site, amounts: &[Option<&str>]) -> World {
    let root = server.admin("Root").await;
    let site = make_site(server, &root).await;
    let values = amounts.iter().map(|amount| json!(amount)).collect();
    kind_world(server, root, &site, text_kind(), currency_kind(), values).await
}

fn assert_refused(refused: &(StatusCode, Value), column: Uuid, reason: &str) {
    let (status, body) = refused;
    assert_eq!(*status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_value", "{body}");
    assert_eq!(body["column"], column.to_string(), "{body}");
    assert_eq!(body["reason"], reason, "{body}");
}

#[tokio::test]
async fn required_on_existing_empties_flags_them() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 8).await;
    let empty = [2, 5, 9, 13, 17];
    let amounts: Vec<String> = (0..20).map(|i| format!("v{i}")).collect();
    let given: Vec<Option<&str>> = (0..20)
        .map(|i| (!empty.contains(&i)).then(|| amounts[i].as_str()))
        .collect();
    let w = amounts_world(&server, &given).await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;

    set_rules(&server, &w, 1, true, false).await;
    assert_eq!(
        rule_rows(&server, w.list).await,
        vec![("required".to_owned(), "copying".to_owned())]
    );
    finish(&state).await;

    assert_eq!(
        rule_rows(&server, w.list).await,
        vec![("required".to_owned(), "done".to_owned())]
    );
    assert_eq!(
        migration(&server, w.list).await,
        ("done".to_owned(), 20, 5, 20, None)
    );
    let found = flags(&server, w.list).await;
    let mut expected: Vec<Uuid> = empty.iter().map(|index| w.items[*index]).collect();
    expected.sort();
    assert_eq!(
        found.iter().map(|flag| flag.0).collect::<Vec<_>>(),
        expected
    );
    for (_, column, reason, old) in &found {
        assert_eq!((*column, reason.as_str(), old), (w.old, "required", &None));
    }
    assert_eq!(marked(&server, &table).await, 5);
    assert_eq!(
        events(&server, "list.migration.finished").await,
        vec![json!({ "list": w.list, "column": w.old, "copied": 20, "unconverted": 5 })]
    );

    // A new item without a value is refused; one of the flagged items given a value is saved
    // and loses its flag.
    let refused = save_value(&server, &w, None, Value::Null).await;
    assert_refused(&refused, w.old, "A value is required.");
    let refused = save_value(&server, &w, Some(w.items[2]), Value::Null).await;
    assert_refused(&refused, w.old, "A value is required.");
    let (status, body) = save_value(&server, &w, Some(w.items[2]), json!("filled")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(flags(&server, w.list).await.len(), 4);
    assert_eq!(marked(&server, &table).await, 4);
    assert!(
        flags(&server, w.list)
            .await
            .iter()
            .all(|flag| flag.0 != w.items[2])
    );
}

#[tokio::test]
async fn unique_on_duplicates_flags_all_but_the_earliest() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = amounts_world(&server, &[Some("a"), Some("a"), Some("a"), Some("b")]).await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;
    let physical = physical(&server, w.list, w.old).await.unwrap();
    let index = format!("{table}_{physical}_ux");

    set_rules(&server, &w, 1, false, true).await;
    assert_eq!(
        rule_rows(&server, w.list).await,
        vec![("unique".to_owned(), "copying".to_owned())]
    );
    assert!(!index_exists(&server, &index).await, "not before the scan");
    finish(&state).await;

    assert_eq!(
        rule_rows(&server, w.list).await,
        vec![("unique".to_owned(), "done".to_owned())]
    );
    assert!(index_exists(&server, &index).await);
    // Two of the three "a" items are flagged: all but the earliest created.
    let earliest: Uuid = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select id from {table} where {physical} = 'a' order by created_at, id limit 1"
    )))
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    let mut expected: Vec<Uuid> = w.items[..3]
        .iter()
        .copied()
        .filter(|item| *item != earliest)
        .collect();
    expected.sort();
    assert_eq!(expected.len(), 2);
    let found = flags(&server, w.list).await;
    assert_eq!(
        found.iter().map(|flag| flag.0).collect::<Vec<_>>(),
        expected
    );
    for (_, column, reason, _) in &found {
        assert_eq!((*column, reason.as_str()), (w.old, "unique"));
    }
    assert_eq!(marked(&server, &table).await, 2);

    // An unflagged new save of "a" is refused; so is a flagged item saved as it is.
    let refused = save_value(&server, &w, None, json!("a")).await;
    assert_refused(&refused, w.old, "That value is already used.");
    let refused = save_value(&server, &w, Some(expected[0]), json!("a")).await;
    assert_refused(&refused, w.old, "That value is already used.");
    assert_eq!(flags(&server, w.list).await.len(), 2, "still flagged");
    // Changed to a free value it saves, and loses its flag.
    let (status, body) = save_value(&server, &w, Some(expected[0]), json!("c")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let found = flags(&server, w.list).await;
    assert_eq!(
        found.iter().map(|flag| flag.0).collect::<Vec<_>>(),
        vec![expected[1]]
    );
    assert_eq!(marked(&server, &table).await, 1);
    // A free value for a new item is fine.
    let (status, body) = save_value(&server, &w, None, json!("d")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn switching_a_rule_off_clears_its_flags() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = amounts_world(&server, &[Some("a"), Some("a"), None, None, Some("b")]).await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;
    let physical = physical(&server, w.list, w.old).await.unwrap();
    let index = format!("{table}_{physical}_ux");

    // Required: the two empty items are flagged, and unflagged again when it goes off.
    set_rules(&server, &w, 1, true, false).await;
    finish(&state).await;
    assert_eq!(flags(&server, w.list).await.len(), 2);
    assert_eq!(marked(&server, &table).await, 2);
    set_rules(&server, &w, 2, false, false).await;
    assert!(flags(&server, w.list).await.is_empty());
    assert_eq!(marked(&server, &table).await, 0);
    assert!(rule_rows(&server, w.list).await.is_empty());

    // Unique: the second "a" is flagged and the index is made; both go when it is off.
    set_rules(&server, &w, 3, false, true).await;
    finish(&state).await;
    assert_eq!(flags(&server, w.list).await.len(), 1);
    assert!(index_exists(&server, &index).await);
    set_rules(&server, &w, 4, false, false).await;
    assert!(flags(&server, w.list).await.is_empty());
    assert_eq!(marked(&server, &table).await, 0);
    assert!(!index_exists(&server, &index).await);
    assert!(rule_rows(&server, w.list).await.is_empty());

    // Both rules can be switched on together: they take turns on the column.
    set_rules(&server, &w, 5, true, true).await;
    finish(&state).await;
    assert_eq!(
        rule_rows(&server, w.list).await,
        vec![
            ("required".to_owned(), "done".to_owned()),
            ("unique".to_owned(), "done".to_owned())
        ]
    );
    assert_eq!(flags(&server, w.list).await.len(), 3);
    assert!(index_exists(&server, &index).await);
}

#[tokio::test]
async fn flags_run_in_batches() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 7).await;
    let given: Vec<Option<&str>> = (0..20)
        .map(|i| if i % 5 < 3 { None } else { Some("x") })
        .collect();
    let w = amounts_world(&server, &given).await;
    let state = server.app_state().await;
    set_rules(&server, &w, 1, true, false).await;

    let running = state
        .db()
        .active_migrations(w.list)
        .await
        .unwrap()
        .remove(0);
    step(&state, &running).await.unwrap();
    let (name, copied, flagged, total, _) = migration(&server, w.list).await;
    assert_eq!((name.as_str(), copied, total), ("copying", 7, 20));
    assert!(flagged > 0 && flagged < 12, "{flagged}");
    assert_eq!(flags(&server, w.list).await.len() as i64, flagged);

    finish(&state).await;
    assert_eq!(
        migration(&server, w.list).await,
        ("done".to_owned(), 20, 12, 20, None)
    );
    assert_eq!(flags(&server, w.list).await.len(), 12);
}

// ---- Fix round 1: refill, repair, removed columns, lock timeouts ----

/// Puts the type (expecting `version`) with exactly these fields.
async fn put_fields(server: &Site, w: &World, version: u32, fields: Vec<Value>) {
    let (status, body) = call(
        server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({ "version": version, "fields": fields, "replaced": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Saves an item with these values (a JSON object by column id).
async fn put_values(server: &Site, w: &World, item: Uuid, values: Value) {
    let path = format!("/api/lists/{}/items/{item}", w.list);
    let (status, current) = call(server, &w.root, Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{current}");
    let (status, body) = call(
        server,
        &w.root,
        Method::PUT,
        &path,
        Some(json!({ "version": current["version"], "values": values, "groups": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn new_required_column_flags_only_empty_items() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 4).await;
    let w = amounts_world(
        &server,
        &[Some("a"), Some("b"), Some("c"), Some("d"), Some("e")],
    )
    .await;
    let state = server.app_state().await;

    // The column is in the type for a while and three items get a value; then it leaves the type
    // (its values stay in Git) and comes back required.
    put_fields(
        &server,
        &w,
        1,
        vec![
            ruled_field(w.old, false, false),
            ruled_field(w.new, false, false),
        ],
    )
    .await;
    finish(&state).await;
    for (item, text) in w.items.iter().zip(["a", "b", "c"]) {
        put_values(
            &server,
            &w,
            *item,
            json!({ (w.old.to_string()): text, (w.new.to_string()): "5.00" }),
        )
        .await;
    }
    put_fields(&server, &w, 2, vec![ruled_field(w.old, false, false)]).await;
    finish(&state).await;
    put_fields(
        &server,
        &w,
        3,
        vec![
            ruled_field(w.old, false, false),
            ruled_field(w.new, true, false),
        ],
    )
    .await;

    // The refill from Git comes first; the scan starts after it and sees the refilled values (the
    // flags below are only right if it did). Re-adding the column also made the server spawn its
    // own repair of the list, which races the calls below for the list's lock and the structure
    // lock: a call that loses either reports the list as pending and does nothing, and the rule
    // is planned only by a call that finds the refill done. So the test does what the workers do,
    // in order, until the real condition holds, and gives up only after a long bound with what
    // it saw: first drive the repair until no refill is owed, then plan and run the scan until
    // its rule row is done.
    let started = tokio::time::Instant::now();
    let give_up = Duration::from_secs(120);
    loop {
        let owed = state
            .db()
            .list_repair_state(w.list)
            .await
            .unwrap()
            .and_then(|repair| repair.refill_generation);
        if owed.is_none() {
            break;
        }
        // A pending list is the answer of a call that lost the lock: try again.
        let _ = server::lists::reconcile::repair_list(&state, w.list).await;
        assert!(
            started.elapsed() < give_up,
            "the refill of the re-added column was never done (still owed: {owed:?})"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let wanted = vec![("required".to_owned(), "done".to_owned())];
    let rows = loop {
        finish(&state).await;
        let rows = rule_rows(&server, w.list).await;
        if rows == wanted {
            break rows;
        }
        assert!(
            started.elapsed() < give_up,
            "the required scan never started and finished; its rows are {rows:?}"
        );
        let _ = server::lists::tables::apply_structure(&state, w.list).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(rows, wanted);
    let found = flags(&server, w.list).await;
    let mut expected: Vec<Uuid> = w.items[3..].to_vec();
    expected.sort();
    assert_eq!(
        found.iter().map(|flag| flag.0).collect::<Vec<_>>(),
        expected,
        "{found:?}"
    );
    for (_, column, reason, _) in &found {
        assert_eq!((*column, reason.as_str()), (w.new, "required"));
    }
}

#[tokio::test]
async fn repair_keeps_unique_flags() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = amounts_world(&server, &[Some("a"), Some("a"), Some("a"), Some("b")]).await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;
    set_rules(&server, &w, 1, false, true).await;
    finish(&state).await;
    let before = flags(&server, w.list).await;
    assert_eq!(before.len(), 2);

    // Rebuild every row from Git: the flagged duplicates must go back in outside the index.
    let pool = server.records_db().test_pool().clone();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "update {table} set version = 'stale'"
    )))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("update lists set synced_tip = null where id = $1")
        .bind(w.list)
        .execute(&pool)
        .await
        .unwrap();
    server::lists::reconcile::repair_list(&state, w.list)
        .await
        .unwrap();

    let stale: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select count(*) from {table} where version = 'stale'"
    )))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stale, 0, "every row was rebuilt");
    assert_eq!(flags(&server, w.list).await, before);
    assert_eq!(marked(&server, &table).await, 2);
}

#[tokio::test]
async fn flags_of_a_removed_column_go() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = amounts_world(&server, &[Some("a"), None, None]).await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;
    set_rules(&server, &w, 1, true, false).await;
    finish(&state).await;
    assert_eq!(flags(&server, w.list).await.len(), 2);

    // The ruled column leaves the type.
    put_fields(&server, &w, 2, vec![ruled_field(w.new, false, false)]).await;
    finish(&state).await;

    assert!(flags(&server, w.list).await.is_empty());
    assert_eq!(marked(&server, &table).await, 0);
    assert!(rule_rows(&server, w.list).await.is_empty());
}

#[tokio::test]
async fn a_lock_timeout_during_a_flag_batch_is_tried_again() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 10).await;
    let w = amounts_world(&server, &[None, None, Some("a"), None]).await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;
    set_rules(&server, &w, 1, true, false).await;
    let running = state
        .db()
        .active_migrations(w.list)
        .await
        .unwrap()
        .remove(0);

    let pool = server.records_db().test_pool().clone();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "lock table {table} in access exclusive mode"
    )))
    .execute(&mut *holder)
    .await
    .unwrap();
    let after = step(&state, &running).await.unwrap();
    assert_eq!(after, MigrationState::Copying, "tried again, not failed");
    assert_eq!(migration(&server, w.list).await.0, "copying");
    holder.rollback().await.unwrap();

    finish(&state).await;
    assert_eq!(migration(&server, w.list).await.0, "done");
    assert_eq!(flags(&server, w.list).await.len(), 3);
}

// ---- jobs: a type update converts its lists one after another ----

/// A text column that becomes a currency column, in a base type with two lists ("Beta" and
/// "Gamma") and a type derived from it with one ("Aardvark"): the job runs Beta, Gamma, Aardvark.
struct Three {
    root: TestUser,
    site: String,
    content_type: Uuid,
    old: Uuid,
    new: Uuid,
    /// `(list, name)` in running order.
    lists: Vec<(Uuid, &'static str)>,
}

async fn make_list_of(
    server: &Site,
    root: &TestUser,
    site: &str,
    name: &str,
    content_type: Uuid,
) -> Uuid {
    let (status, list) = call(
        server,
        root,
        Method::POST,
        &format!("/api/sites/{site}/lists"),
        Some(json!({ "name": name, "type": content_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    Uuid::parse_str(list["id"].as_str().unwrap()).unwrap()
}

async fn add_items(server: &Site, root: &TestUser, list: Uuid, old: Uuid, count: usize) {
    for index in 0..count {
        let (status, saved) = call(
            server,
            root,
            Method::POST,
            &format!("/api/lists/{list}/items"),
            Some(json!({ "values": { (old.to_string()): (index + 1).to_string() }, "groups": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
    }
}

async fn three_lists(server: &Site, items: usize) -> Three {
    let root = server.admin("Root").await;
    let site = make_site(server, &root).await;
    let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(server, &root, old, "Amount", text_kind()).await;
    new_column(server, &root, new, "Amount (new)", currency_kind()).await;
    let content_type = Uuid::new_v4();
    let (status, body) = call(
        server,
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
    let derived = Uuid::new_v4();
    let (status, body) = call(
        server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": derived,
            "name": "Rush invoice",
            "description": "",
            "parent": content_type,
            "fields": [],
            "groups": [],
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // Made out of order, so that the order of the job is not the order of making.
    let mut lists = Vec::new();
    for (name, of_type) in [
        ("Gamma", content_type),
        ("Aardvark", derived),
        ("Beta", content_type),
    ] {
        let list = make_list_of(server, &root, &site, name, of_type).await;
        add_items(server, &root, list, old, items).await;
        lists.push((list, name));
    }
    let order = ["Beta", "Gamma", "Aardvark"];
    lists.sort_by_key(|(_, name)| order.iter().position(|wanted| wanted == name));
    Three {
        root,
        site,
        content_type,
        old,
        new,
        lists,
    }
}

async fn replace_in_three(server: &Site, w: &Three) -> Value {
    let (status, body) = put_type(
        server,
        &w.root,
        w.content_type,
        1,
        &[w.new],
        json!([{ "old": w.old, "new": w.new }]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn progress(server: &Site, user: &TestUser, content_type: Uuid) -> (StatusCode, Value) {
    call(
        server,
        user,
        Method::GET,
        &format!("/api/types/{content_type}/progress"),
        None,
    )
    .await
}

fn states_of(progress: &Value) -> Vec<String> {
    progress["lists"]
        .as_array()
        .unwrap()
        .iter()
        .map(|list| list["state"].as_str().unwrap().to_owned())
        .collect()
}

/// How many migrations of these lists are being copied now.
async fn copying_now(server: &Site, lists: &[Uuid]) -> i64 {
    sqlx::query_scalar(
        "select count(*) from list_migrations where state = 'copying' and list_id = any($1)",
    )
    .bind(lists)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap()
}

async fn migrations_of(server: &Site, list: Uuid) -> i64 {
    sqlx::query_scalar("select count(*) from list_migrations where list_id = $1")
        .bind(list)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn type_update_converts_lists_one_after_another() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 10).await;
    let w = three_lists(&server, 25).await;
    let state = server.app_state().await;
    let ids: Vec<Uuid> = w.lists.iter().map(|(list, _)| *list).collect();

    let put = replace_in_three(&server, &w).await;

    // The job is made with the update, and the first list has its turn at once.
    let (status, first) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["job"], put["job"], "{first}");
    assert!(first["job"].is_string(), "{first}");
    assert_eq!(
        (first["done"].clone(), first["of"].clone()),
        (json!(0), json!(3))
    );
    assert_eq!(first["type_version"], json!(2));
    let names: Vec<&str> = first["lists"]
        .as_array()
        .unwrap()
        .iter()
        .map(|list| list["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Beta", "Gamma", "Aardvark"], "{first}");
    assert_eq!(states_of(&first), ["running", "waiting", "waiting"]);
    assert_eq!(first["lists"][0]["id"], json!(ids[0]));
    assert_eq!(first["lists"][0]["site"], json!(w.site));
    assert_eq!(migrations_of(&server, ids[0]).await, 1);
    assert_eq!(migrations_of(&server, ids[1]).await, 0);
    assert_eq!(migrations_of(&server, ids[2]).await, 0);

    // A list waiting for its turn is still served with the old column and takes saves.
    let (status, shown) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}", ids[2]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        shown["resolved"]["root"]["fields"][0]["column"]["id"],
        json!(w.old),
        "{shown}"
    );
    let (status, saved) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", ids[2]),
        Some(json!({ "values": { (w.old.to_string()): "99" }, "groups": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");

    let mut seen_done = vec![0_i64];
    for _ in 0..3000 {
        assert!(copying_now(&server, &ids).await <= 1, "two lists copying");
        let (_, now) = progress(&server, &w.root, w.content_type).await;
        let done = now["done"].as_i64().unwrap();
        if seen_done.last() != Some(&done) {
            seen_done.push(done);
        }
        if !advance(&state).await.unwrap() {
            break;
        }
    }
    assert_eq!(seen_done, [0, 1, 2, 3]);

    let (_, last) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(states_of(&last), ["done", "done", "done"], "{last}");
    assert_eq!(
        (last["done"].clone(), last["of"].clone()),
        (json!(3), json!(3))
    );
    for (index, list) in last["lists"].as_array().unwrap().iter().enumerate() {
        let expected = if index == 2 { 26 } else { 25 };
        assert_eq!(list["total"], json!(expected), "{list}");
        assert_eq!(list["copied"], json!(expected), "{list}");
        assert_eq!(list["unconverted"], json!(0), "{list}");
        assert_eq!(list["error"], Value::Null, "{list}");
        assert_eq!(migration(&server, ids[index]).await.0, "done");
        let table = item_table(&server, ids[index]).await;
        let new_physical = physical(&server, ids[index], w.new).await.unwrap();
        let values = column_values(&server, &table, &new_physical).await;
        assert_eq!(values.len(), expected as usize);
        assert!(values.values().all(Option::is_some), "{values:?}");
    }
}

/// Makes the migration of `list` fail by taking its target column away, once it has started.
async fn break_target(server: &Site, list: Uuid) -> bool {
    let target: Option<String> = sqlx::query_scalar(
        "select target ->> 'physical' from list_migrations where list_id = $1 and state = 'copying'",
    )
    .bind(list)
    .fetch_optional(server.records_db().test_pool())
    .await
    .unwrap();
    let Some(target) = target else {
        return false;
    };
    let table = item_table(server, list).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "alter table {table} drop column {target}"
    )))
    .execute(server.records_db().test_pool())
    .await
    .unwrap();
    true
}

#[tokio::test]
async fn a_failed_list_stops_alone() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 10).await;
    let w = three_lists(&server, 25).await;
    let state = server.app_state().await;
    let ids: Vec<Uuid> = w.lists.iter().map(|(list, _)| *list).collect();
    replace_in_three(&server, &w).await;

    let mut broken = false;
    for _ in 0..3000 {
        broken = broken || break_target(&server, ids[1]).await;
        if !advance(&state).await.unwrap() {
            break;
        }
    }
    assert!(broken, "the second list never started");

    // The second list failed; the first and the third finished.
    let (_, after) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(states_of(&after), ["done", "failed", "done"], "{after}");
    assert_eq!(
        (after["done"].clone(), after["of"].clone()),
        (json!(2), json!(3))
    );
    assert!(
        after["lists"][1]["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{after}"
    );
    assert_eq!(migration(&server, ids[0]).await.0, "done");
    assert_eq!(migration(&server, ids[1]).await.0, "failed");
    assert_eq!(migration(&server, ids[2]).await.0, "done");
    assert_eq!(copying_now(&server, &ids).await, 0);
    // A list that is not failed cannot be tried again.
    let (status, body) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/types/{}/progress/{}/retry", w.content_type, ids[0]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Retry: it waits, then its turn comes and a new migration converts it.
    let (status, body) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/types/{}/progress/{}/retry", w.content_type, ids[1]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (_, waiting) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(
        states_of(&waiting),
        ["done", "waiting", "done"],
        "{waiting}"
    );
    assert_eq!(waiting["lists"][1]["error"], Value::Null);
    finish(&state).await;

    let (_, last) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(states_of(&last), ["done", "done", "done"], "{last}");
    assert_eq!(
        (last["done"].clone(), last["of"].clone()),
        (json!(3), json!(3))
    );
    // The failed migration stays as history, and is not counted twice.
    assert_eq!(migrations_of(&server, ids[1]).await, 2);
    assert_eq!(last["lists"][1]["total"], json!(25), "{last}");
    assert_eq!(last["lists"][1]["copied"], json!(25), "{last}");
    let table = item_table(&server, ids[1]).await;
    let new_physical = physical(&server, ids[1], w.new).await.unwrap();
    let values = column_values(&server, &table, &new_physical).await;
    assert!(values.values().all(Option::is_some), "{values:?}");
}

/// A list whose type cannot be read keeps putting its steps off. Many quick passes do not fail
/// it; once the retry window has passed with no progress (on the test clock) it stops as failed
/// with a reason code, the job moves on to the next list, and Retry starts it again.
#[tokio::test]
async fn a_list_that_cannot_be_read_fails_after_its_retries() {
    let hook = Arc::new(std::sync::Mutex::new(None::<Uuid>));
    let installed = Arc::clone(&hook);
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let installed_clock = Arc::clone(&clock);
    let server = spawn_server_config_without_workers(move |c| {
        c.list_migration.copy_batch = 10;
        c.list_migration.unreadable_list = Some(installed);
        c.list_migration.retry_clock = Some(installed_clock);
    })
    .await;
    let w = three_lists(&server, 25).await;
    let state = server.app_state().await;
    let ids: Vec<Uuid> = w.lists.iter().map(|(list, _)| *list).collect();
    *hook.lock().unwrap() = Some(ids[1]);
    replace_in_three(&server, &w).await;

    // Many passes in a moment: the window has not passed, so the list is not failed.
    for _ in 0..100 {
        advance(&state).await.unwrap();
    }
    let (_, early) = progress(&server, &w.root, w.content_type).await;
    assert_ne!(states_of(&early)[1], "failed", "{early}");
    clock.fetch_add(
        migrate::RETRY_WINDOW.as_millis() as u64 + 1_000,
        std::sync::atomic::Ordering::SeqCst,
    );

    // Every pass is bounded; the loop ends on the state reached, not on a count of passes.
    let mut states = Vec::new();
    for _ in 0..3000 {
        advance(&state).await.unwrap();
        let (_, now) = progress(&server, &w.root, w.content_type).await;
        states = states_of(&now);
        if states.iter().all(|s| s == "done" || s == "failed") {
            break;
        }
    }
    assert_eq!(states, ["done", "failed", "done"]);

    let (_, after) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(
        after["lists"][1]["error"],
        json!("retries_exhausted"),
        "{after}"
    );
    assert_eq!(
        (after["done"].clone(), after["of"].clone()),
        (json!(2), json!(3))
    );
    assert_eq!(migration(&server, ids[1]).await.0, "failed");
    assert_eq!(migration(&server, ids[2]).await.0, "done");
    let failed = events(&server, "list.migration.failed").await;
    assert!(
        failed
            .iter()
            .all(|event| !event.to_string().contains("retries")),
        "events carry ids and counts only: {failed:?}"
    );

    // The trouble is over; Retry starts the list again and it converts.
    *hook.lock().unwrap() = None;
    let (status, body) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/types/{}/progress/{}/retry", w.content_type, ids[1]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    finish(&state).await;
    let (_, last) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(states_of(&last), ["done", "done", "done"], "{last}");
    assert_eq!(last["lists"][1]["error"], Value::Null, "{last}");
    assert_eq!(last["lists"][1]["copied"], json!(25), "{last}");
}

/// A list whose conversion is done but whose structure cannot be settled (a refill that keeps
/// failing) fails after its retries as well, and the job goes on.
#[tokio::test]
async fn a_list_that_cannot_settle_fails_after_its_retries() {
    let hook = Arc::new(std::sync::Mutex::new(None::<Uuid>));
    let installed = Arc::clone(&hook);
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let installed_clock = Arc::clone(&clock);
    let server = spawn_server_config_without_workers(move |c| {
        c.list_migration.copy_batch = 10;
        c.list_migration.unreadable_list = Some(installed);
        c.list_migration.retry_clock = Some(installed_clock);
    })
    .await;
    let w = three_lists(&server, 25).await;
    let state = server.app_state().await;
    let ids: Vec<Uuid> = w.lists.iter().map(|(list, _)| *list).collect();
    replace_in_three(&server, &w).await;

    // The second list's conversion runs to its last step, and only then its turn cannot settle.
    let mut states = Vec::new();
    let mut hooked = false;
    for _ in 0..3000 {
        advance(&state).await.unwrap();
        let dropping: i64 = sqlx::query_scalar(
            "select count(*) from list_migrations where list_id = $1 and state = 'dropping'",
        )
        .bind(ids[1])
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
        if dropping > 0 && !hooked {
            *hook.lock().unwrap() = Some(ids[1]);
            hooked = true;
            // Many quick passes: the window has not passed, so nothing fails yet.
            for _ in 0..100 {
                advance(&state).await.unwrap();
            }
            let (_, early) = progress(&server, &w.root, w.content_type).await;
            assert_ne!(states_of(&early)[1], "failed", "{early}");
            clock.fetch_add(
                migrate::RETRY_WINDOW.as_millis() as u64 + 1_000,
                std::sync::atomic::Ordering::SeqCst,
            );
        }
        let (_, now) = progress(&server, &w.root, w.content_type).await;
        states = states_of(&now);
        if states.iter().all(|s| s == "done" || s == "failed") {
            break;
        }
    }
    assert_eq!(states, ["done", "failed", "done"]);
    let (_, after) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(
        after["lists"][1]["error"],
        json!("retries_exhausted"),
        "{after}"
    );
    assert_eq!(migration(&server, ids[1]).await.0, "done");

    *hook.lock().unwrap() = None;
    let (status, body) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/types/{}/progress/{}/retry", w.content_type, ids[1]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    finish(&state).await;
    let (_, last) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(states_of(&last), ["done", "done", "done"], "{last}");
    assert_eq!(last["lists"][1]["error"], Value::Null, "{last}");
}

async fn grant_role(server: &Site, root: &TestUser, node: &str, user: &TestUser, role: &str) {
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

#[tokio::test]
async fn progress_needs_view_and_retry_needs_manage() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 10).await;
    let root = server.admin("Root").await;
    let (viewer, editor, owner, stranger) = (
        server.user("Vera").await,
        server.user("Eddie").await,
        server.user("Oona").await,
        server.user("Sam").await,
    );
    let (status, made) = call(
        &server,
        &root,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Team" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let site = made["id"].as_str().unwrap().to_owned();
    grant_role(&server, &root, &site, &viewer, "viewer").await;
    grant_role(&server, &root, &site, &editor, "editor").await;
    grant_role(&server, &root, &site, &owner, "owner").await;

    // A site type, with one list of three items whose conversion is made to fail.
    let (old, new, content_type) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for (id, name, kind) in [
        (old, "Amount", text_kind()),
        (new, "Amount (new)", currency_kind()),
    ] {
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            &format!("/api/columns?site={site}"),
            Some(json!({
                "id": id, "name": name, "description": "", "group": "General", "kind": kind,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        &format!("/api/types?site={site}"),
        Some(json!({
            "id": content_type, "name": "Invoice", "description": "", "parent": null,
            "fields": [field(old)], "groups": [], "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = make_list_of(&server, &root, &site, "Invoices", content_type).await;
    add_items(&server, &root, list, old, 3).await;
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
    assert!(break_target(&server, list).await);
    finish(&server.app_state().await).await;
    let (_, failed) = progress(&server, &root, content_type).await;
    assert_eq!(states_of(&failed), ["failed"], "{failed}");

    // Anyone who may see the site's type sees its progress; nobody else does.
    for user in [&viewer, &editor, &owner, &root] {
        let (status, body) = progress(&server, user, content_type).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(states_of(&body), ["failed"]);
    }
    let (status, body) = progress(&server, &stranger, content_type).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Only someone who manages the site may try again.
    let retry = format!("/api/types/{content_type}/progress/{list}/retry");
    for user in [&viewer, &editor] {
        let (status, body) = call(&server, user, Method::POST, &retry, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let (status, body) = call(&server, &stranger, Method::POST, &retry, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (_, still) = progress(&server, &root, content_type).await;
    assert_eq!(states_of(&still), ["failed"], "nothing changed: {still}");
    let (status, body) = call(&server, &owner, Method::POST, &retry, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (_, waiting) = progress(&server, &root, content_type).await;
    assert_eq!(states_of(&waiting), ["waiting"], "{waiting}");

    // An organisation type: everyone sees its progress, only an administrator retries.
    let w = world(&server, &texts(3, &[])).await;
    replace(&server, &w).await;
    let pat = server.user("Pat").await;
    let (status, body) = progress(&server, &pat, w.content_type).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["of"], json!(1));
    // Pat cannot see the Finance site's list: it is counted, but not named.
    assert_eq!(body["lists"], json!([]), "{body}");
    let (status, body) = progress(&server, &root, w.content_type).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["lists"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["lists"][0]["id"], json!(w.list));
    // Given the site, Pat sees it.
    let finance = body["lists"][0]["site"].as_str().unwrap().to_owned();
    grant_role(&server, &root, &finance, &pat, "viewer").await;
    let (_, shown) = progress(&server, &pat, w.content_type).await;
    assert_eq!(shown["lists"].as_array().unwrap().len(), 1, "{shown}");
    let (status, body) = call(
        &server,
        &pat,
        Method::POST,
        &format!("/api/types/{}/progress/{}/retry", w.content_type, w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // A type without an update has no job.
    let (status, none) = progress(&server, &pat, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{none}");
    let plain = Uuid::new_v4();
    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": plain, "name": "Plain", "description": "", "parent": null,
            "fields": [field(w.new)], "groups": [], "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, bare) = progress(&server, &pat, plain).await;
    assert_eq!(status, StatusCode::OK, "{bare}");
    assert_eq!(bare["job"], Value::Null, "{bare}");
    assert_eq!(
        (bare["done"].clone(), bare["of"].clone()),
        (json!(0), json!(0))
    );
    assert_eq!(bare["lists"], json!([]));
}

#[tokio::test]
async fn job_ahead_of_its_type_version_is_not_claimed() {
    // The window between making a job and committing its type version: nothing is claimed, so
    // no list can start before the version is there to plan from.
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 10).await;
    let w = three_lists(&server, 1).await;
    let state = server.app_state().await;
    let ids: Vec<Uuid> = w.lists.iter().map(|(list, _)| *list).collect();
    let job = state
        .db()
        .create_job(w.content_type, 2, None, &ids)
        .await
        .unwrap();
    assert!(state.db().claim_next_job_list().await.unwrap().is_none());
    assert!(!advance(&state).await.unwrap());
    // Deleted again, as when the commit fails.
    state.db().delete_job(job).await.unwrap();
    let (_, none) = progress(&server, &w.root, w.content_type).await;
    assert_eq!(none["job"], Value::Null, "{none}");
}

#[tokio::test]
async fn job_survives_restart() {
    let data = tempfile::tempdir().unwrap();
    let db = records::test_support::TestDb::create().await;
    let settings = |c: &mut server::Config| c.list_migration.copy_batch = 10;
    // Neither server runs its workers: the test takes the steps itself (what a worker tick does),
    // so that where the first one is stopped is a fact of the steps taken, not of a race between
    // a worker and the stop.
    let mut first = StoppableServer::start_without_workers(data.path(), &db, settings);
    let w = three_lists(&first, 60).await;
    let ids: Vec<Uuid> = w.lists.iter().map(|(list, _)| *list).collect();
    replace_in_three(&first, &w).await;

    // Run the first list to its end, and let the second begin; stop the server there.
    let first_state = first.app_state().await;
    let list_states = |server: &Site| {
        let pool = server.records_db().test_pool().clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "select state from structure_job_lists order by position",
            )
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let started = tokio::time::Instant::now();
    let states = loop {
        advance(&first_state).await.unwrap();
        let states = list_states(&first).await;
        let done = states.iter().filter(|state| *state == "done").count();
        if (1..3).contains(&done) {
            break states;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "the job never had one list done and another not: {states:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    first.stop();
    assert!(states.iter().any(|state| state != "done"), "{states:?}");

    // A new server picks the job up where it was.
    let second = StoppableServer::start_without_workers(data.path(), &db, settings);
    let state = second.app_state().await;
    assert_eq!(
        list_states(&second).await,
        states,
        "the stopped server changed the job after the stop"
    );
    let started = tokio::time::Instant::now();
    loop {
        advance(&state).await.unwrap();
        let (_, now) = progress(&second, &w.root, w.content_type).await;
        assert!(copying_now(&second, &ids).await <= 1, "two lists copying");
        if now["done"] == json!(3) {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "never finished: {now}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for list in &ids {
        assert_eq!(migration(&second, *list).await.0, "done");
        let table = item_table(&second, *list).await;
        let new_physical = physical(&second, *list, w.new).await.unwrap();
        let values = column_values(&second, &table, &new_physical).await;
        assert_eq!(values.len(), 60);
        assert!(values.values().all(Option::is_some), "{values:?}");
    }
}

// ---- flags, old values and views after a column is replaced ----

async fn get_item_answer(server: &Site, w: &World, item: Uuid) -> Value {
    let (status, body) = call(
        server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn query_list(server: &Site, w: &World, body: Value) -> Value {
    let (status, answer) = call(
        server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/query", w.list),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer
}

#[tokio::test]
async fn flagged_item_shows_old_value() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = world(&server, &texts(12, &[3])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;

    // The list says what is being copied.
    let (status, list) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["flagged"], 0, "{list}");
    assert_eq!(
        list["migrations"],
        json!([{
            "column": w.new,
            "name": "Amount (new)",
            "state": "copying",
            "copied": 0,
            "total": 12,
        }]),
        "{list}"
    );

    // A save during the copy whose value will not convert answers with the flag.
    let (status, saved) = save_amount(&server, &w, Some(w.items[0]), "n/a").await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        saved["flags"],
        json!([{ "column": w.new, "reason": "unconverted", "old": "n/a" }]),
        "{saved}"
    );

    finish(&state).await;

    // The value that did not convert in the copy shows its old value; a good one has no flag.
    let flagged = get_item_answer(&server, &w, w.items[3]).await;
    assert_eq!(
        flagged["flags"],
        json!([{ "column": w.new, "reason": "unconverted", "old": "n/a" }]),
        "{flagged}"
    );
    assert!(flagged["item"]["values"][w.new.to_string()].is_null());
    let good = get_item_answer(&server, &w, w.items[5]).await;
    assert_eq!(good["flags"], json!([]), "{good}");

    // A save that corrects the value clears the flag in the answer too.
    let path = format!("/api/lists/{}/items/{}", w.list, w.items[3]);
    let (status, fixed) = call(
        &server,
        &w.root,
        Method::PUT,
        &path,
        Some(json!({
            "version": flagged["version"],
            "values": { (w.new.to_string()): "4.5" },
            "groups": {},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fixed}");
    assert_eq!(fixed["flags"], json!([]), "{fixed}");

    let (_, list) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}", w.list),
        None,
    )
    .await;
    assert_eq!(list["flagged"], 1, "{list}");
    assert_eq!(list["migrations"], json!([]), "{list}");
}

#[tokio::test]
async fn flagged_filter_finds_only_flagged() {
    let server = spawn_server_config_without_workers(|_| {}).await;
    let bad = [2, 7, 19];
    let w = world(&server, &texts(30, &bad)).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    finish(&state).await;

    let answer = query_list(
        &server,
        &w,
        json!({ "flagged": true, "offset": 0, "limit": 50, "tz": "UTC" }),
    )
    .await;
    assert_eq!(answer["total"], 3, "{answer}");
    let mut found: Vec<String> = answer["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    found.sort();
    let mut expected: Vec<String> = bad.iter().map(|i| w.items[*i].to_string()).collect();
    expected.sort();
    assert_eq!(found, expected, "{answer}");

    for body in [
        json!({ "offset": 0, "limit": 50, "tz": "UTC" }),
        json!({ "flagged": false, "offset": 0, "limit": 50, "tz": "UTC" }),
    ] {
        let all = query_list(&server, &w, body).await;
        assert_eq!(all["total"], 30, "{all}");
    }
}

fn view_json(id: Uuid, name: &str, column: Uuid) -> Value {
    json!({
        "id": id,
        "name": name,
        "parent": null,
        "columns": [{ "column": column, "width": null }],
        "filters": [{ "column": column, "condition": { "op": "contains", "text": "1" } }],
        "sort": [{ "column": column, "descending": true }],
        "page_size": 25,
        "mode": "table",
        "kanban": null,
        "pinned": [],
    })
}

#[tokio::test]
async fn view_on_replaced_column_follows_it() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = world(&server, &texts(12, &[])).await;
    let state = server.app_state().await;
    let (shared_id, sent_id) = (Uuid::new_v4(), Uuid::new_v4());
    let (status, body) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{shared_id}", w.list),
        Some(json!({
            "view": view_json(shared_id, "By amount", w.old),
            "base": null,
            "views_version": 0,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/personal/{sent_id}", w.list),
        Some(json!({ "view": view_json(sent_id, "Mine", w.old) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let views_path = format!("/api/lists/{}/views", w.list);
    replace(&server, &w).await;

    // While the copy runs the list is served with the old column, and so are its views.
    let (_, during) = call(&server, &w.root, Method::GET, &views_path, None).await;
    assert_eq!(during["shared"][0]["sort"][0]["column"], json!(w.old));
    assert_eq!(during["shared"][0]["filters"].as_array().unwrap().len(), 1);
    assert_eq!(during["dropped"], json!([]), "{during}");

    finish(&state).await;

    // After the switch both views sort on the new column and report the text filter they lost.
    let (status, after) = call(&server, &w.root, Method::GET, &views_path, None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    for view in [&after["shared"][0], &after["personal"][0]["view"]] {
        assert_eq!(view["columns"][0]["column"], json!(w.new), "{view}");
        assert_eq!(
            view["sort"],
            json!([{ "column": w.new, "descending": true }])
        );
        assert_eq!(view["filters"], json!([]), "{view}");
    }
    // The server gives a new personal view its own identifier.
    let personal_id = after["personal"][0]["view"]["id"].clone();
    let dropped = after["dropped"].as_array().unwrap();
    assert_eq!(dropped.len(), 2, "{after}");
    for view in [json!(shared_id), personal_id.clone()] {
        assert!(
            dropped.contains(&json!({ "view": view, "column": w.new, "kind": "filter" })),
            "{after}"
        );
    }

    // A query by the saved view sorts on the new column; the dropped filter is counted.
    let answer = query_list(
        &server,
        &w,
        json!({ "view": shared_id, "offset": 0, "limit": 25, "tz": "UTC" }),
    )
    .await;
    assert_eq!(answer["total"], 12, "{answer}");
    assert_eq!(answer["dropped"], 1, "{answer}");
    assert_eq!(answer["items"][0]["id"], json!(w.items[11]), "{answer}");

    // The stored view is rewritten only when it is saved: publishing what the page holds works
    // against the fingerprint the page knows, and then nothing is left to drop.
    let held = after["shared"][0].clone();
    let base = serde_json::from_value::<revisions::ViewRecord>(held.clone())
        .unwrap()
        .fingerprint();
    let (status, body) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{shared_id}", w.list),
        Some(json!({ "view": held, "base": base, "views_version": 0 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, saved) = call(&server, &w.root, Method::GET, &views_path, None).await;
    assert_eq!(saved["shared"][0]["columns"][0]["column"], json!(w.new));
    let dropped = saved["dropped"].as_array().unwrap();
    assert_eq!(
        dropped.len(),
        1,
        "only the personal view is still upgraded: {saved}"
    );
    assert_eq!(dropped[0]["view"], personal_id);
}

#[tokio::test]
async fn save_with_old_type_version_and_replaced_field_is_409() {
    let server = spawn_server_config_without_workers(|_| {}).await;
    let w = world(&server, &texts(3, &[])).await;
    let state = server.app_state().await;
    replace(&server, &w).await;
    finish(&state).await;
    let path = format!("/api/lists/{}/items/{}", w.list, w.items[0]);
    let current = get_item_answer(&server, &w, w.items[0]).await;

    // A page that still holds the old column (type version 1) is told the type changed.
    let (status, body) = call(
        &server,
        &w.root,
        Method::PUT,
        &path,
        Some(json!({
            "version": current["version"],
            "type_version": 1,
            "values": { (w.old.to_string()): "77" },
            "groups": {},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "type_changed");
    assert_eq!(body["resolved"]["version"], 2, "{body}");
    assert_eq!(
        body["resolved"]["root"]["fields"][0]["column"]["id"],
        json!(w.new)
    );

    // The same page, once it reads the new type, saves.
    let (status, body) = call(
        &server,
        &w.root,
        Method::PUT,
        &path,
        Some(json!({
            "version": current["version"],
            "type_version": 2,
            "values": { (w.new.to_string()): "77" },
            "groups": {},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_copy_of_a_shared_view_still_matches_it_after_a_switch() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = world(&server, &texts(6, &[])).await;
    let state = server.app_state().await;
    let shared_id = Uuid::new_v4();
    let shared = view_json(shared_id, "By amount", w.old);
    let (status, body) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{shared_id}", w.list),
        Some(json!({ "view": shared, "base": null, "views_version": 0 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let fingerprint = |view: &Value| {
        serde_json::from_value::<revisions::ViewRecord>(view.clone())
            .unwrap()
            .fingerprint()
    };
    let mut copy = shared.clone();
    copy["id"] = json!(Uuid::new_v4());
    copy["parent"] = json!(shared_id);
    copy["auto"] = json!(true);
    copy["base"] = json!(fingerprint(&shared));
    let (status, body) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!(
            "/api/lists/{}/views/personal/{}",
            w.list,
            copy["id"].as_str().unwrap()
        ),
        Some(json!({ "view": copy })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let views_path = format!("/api/lists/{}/views", w.list);
    let base_of = |views: &Value| views["personal"][0]["view"]["base"].clone();

    let (_, before) = call(&server, &w.root, Method::GET, &views_path, None).await;
    assert_eq!(base_of(&before), json!(fingerprint(&before["shared"][0])));

    replace(&server, &w).await;
    finish(&state).await;

    // The shared view is read upgraded, and so its fingerprint changed; the copy's base follows.
    let (_, after) = call(&server, &w.root, Method::GET, &views_path, None).await;
    assert_ne!(
        fingerprint(&after["shared"][0]),
        fingerprint(&before["shared"][0])
    );
    assert_eq!(
        base_of(&after),
        json!(fingerprint(&after["shared"][0])),
        "{after}"
    );
}

// ---- Switching a group between single and repeating (plan 3, Task 14) ----

/// A list whose type has a title and one group "Details" (single or repeating) with one text
/// field, and an item for each of `notes` (`None` leaves the group empty).
struct FlipWorld {
    root: TestUser,
    list: Uuid,
    content_type: Uuid,
    group: Uuid,
    title: Uuid,
    note: Uuid,
    items: Vec<Uuid>,
}

fn details(group: Uuid, note: Uuid, repeating: bool) -> Value {
    json!({
        "id": group,
        "name": "Details",
        "repeating": repeating,
        "fields": [field(note)],
        "groups": [],
    })
}

async fn flip_world(server: &Site, repeating: bool, notes: &[Vec<&str>]) -> FlipWorld {
    let root = server.admin("Root").await;
    let site = make_site(server, &root).await;
    let (title, note, group) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    new_column(server, &root, title, "Title", text_kind()).await;
    new_column(server, &root, note, "Note", text_kind()).await;
    let content_type = Uuid::new_v4();
    let (status, body) = call(
        server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type,
            "name": "Tickets",
            "description": "",
            "parent": null,
            "fields": [field(title)],
            "groups": [details(group, note, repeating)],
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, list) = call(
        server,
        &root,
        Method::POST,
        &format!("/api/sites/{site}/lists"),
        Some(json!({ "name": "Tickets", "type": content_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    let list = Uuid::parse_str(list["id"].as_str().unwrap()).unwrap();
    let mut items = Vec::new();
    for (index, entries) in notes.iter().enumerate() {
        let entries: Vec<Value> = entries
            .iter()
            .map(|text| json!({ "values": { (note.to_string()): text }, "groups": {} }))
            .collect();
        let (status, saved) = call(
            server,
            &root,
            Method::POST,
            &format!("/api/lists/{list}/items"),
            Some(json!({
                "values": { (title.to_string()): format!("Ticket {index}") },
                "groups": { (group.to_string()): entries },
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        items.push(Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap());
    }
    FlipWorld {
        root,
        list,
        content_type,
        group,
        title,
        note,
        items,
    }
}

async fn set_repeating(
    server: &Site,
    w: &FlipWorld,
    version: u32,
    repeating: bool,
) -> (StatusCode, Value) {
    call(
        server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": version,
            "groups": [details(w.group, w.note, repeating)],
        })),
    )
    .await
}

/// The table a repeating group lives in, if it is repeating now.
async fn group_table(server: &Site, w: &FlipWorld) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "select physical from list_group_map where list_id = $1 and group_id = $2",
    )
    .bind(w.list)
    .bind(w.group)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap()
}

/// `(entry id, item, pos, note)` of every entry in the group's table, by item.
async fn entries(server: &Site, w: &FlipWorld) -> Vec<(Uuid, Uuid, i32, Option<String>)> {
    let table = group_table(server, w).await.unwrap();
    let column = physical(server, w.list, w.note).await.unwrap();
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select id, item_id, pos, {column}::text from {table} order by item_id, pos, id"
    )))
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap()
}

async fn group_migration_state(server: &Site, list: Uuid) -> String {
    sqlx::query_scalar(
        "select state from list_migrations where list_id = $1 and kind = 'group' \
         order by created_at desc limit 1",
    )
    .bind(list)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn single_to_repeating_keeps_values_as_one_entry() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = flip_world(
        &server,
        false,
        &[
            vec!["alpha"],
            vec!["beta"],
            vec![],
            vec!["gamma"],
            vec!["delta"],
        ],
    )
    .await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;
    let old_physical = physical(&server, w.list, w.note).await.unwrap();
    assert!(table_columns(&server, &table).await.contains(&old_physical));

    let (status, body) = set_repeating(&server, &w, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(group_migration_state(&server, w.list).await, "copying");
    finish(&state).await;

    assert_eq!(group_migration_state(&server, w.list).await, "done");
    let found = entries(&server, &w).await;
    let mut expected: Vec<(Uuid, Uuid, i32, Option<String>)> =
        [(0, "alpha"), (1, "beta"), (3, "gamma"), (4, "delta")]
            .iter()
            .map(|(index, text)| {
                let item = w.items[*index];
                (
                    records::flip_entry_id(item, w.group),
                    item,
                    0,
                    Some((*text).to_owned()),
                )
            })
            .collect();
    expected.sort_by_key(|entry| entry.1);
    assert_eq!(found, expected);
    // The item table no longer holds the group's column.
    assert!(!table_columns(&server, &table).await.contains(&old_physical));
    assert_eq!(marked(&server, &table).await, 0);
    assert_eq!(flags(&server, w.list).await, Vec::new());

    // Read through the API: the one entry, and none for the item that had no value.
    let item = get_flip_item(&server, &w, w.items[1]).await;
    assert_eq!(
        item["item"]["groups"][w.group.to_string()][0]["values"][w.note.to_string()],
        "beta",
        "{item}"
    );
    let empty = get_flip_item(&server, &w, w.items[2]).await;
    assert_eq!(
        empty["item"]["groups"][w.group.to_string()],
        json!([]),
        "{empty}"
    );
}

async fn get_flip_item(server: &Site, w: &FlipWorld, item: Uuid) -> Value {
    let (status, body) = call(
        server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn repeating_to_single_flags_extra_entries() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = flip_world(
        &server,
        true,
        &[
            vec!["one", "two", "three"],
            vec!["solo"],
            vec![],
            vec!["a", "b"],
        ],
    )
    .await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;
    let old_table = group_table(&server, &w).await.unwrap();

    let (status, body) = set_repeating(&server, &w, 1, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    finish(&state).await;

    assert_eq!(group_migration_state(&server, w.list).await, "done");
    assert_eq!(group_table(&server, &w).await, None);
    // The old group table is gone, and the first entry of each item is in the item table.
    let tables: Vec<String> = sqlx::query_scalar(
        "select table_name::text from information_schema.tables where table_schema = current_schema() \
         and table_name = $1",
    )
    .bind(&old_table)
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap();
    assert!(tables.is_empty(), "{tables:?}");
    let column = physical(&server, w.list, w.note).await.unwrap();
    let values = column_values(&server, &table, &column).await;
    assert_eq!(values[&w.items[0]].as_deref(), Some("one"));
    assert_eq!(values[&w.items[1]].as_deref(), Some("solo"));
    assert_eq!(values[&w.items[2]], None);
    assert_eq!(values[&w.items[3]].as_deref(), Some("a"));

    // The items that held more are flagged, with the other entries as the old value.
    let found = flags(&server, w.list).await;
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0].0.min(found[1].0), w.items[0].min(w.items[3]));
    for (item, group, reason, old) in &found {
        assert_eq!((*group, reason.as_str()), (w.group, "unconverted"));
        let old = old.as_ref().unwrap().as_array().unwrap();
        let texts: Vec<&str> = old
            .iter()
            .map(|entry| entry["values"][w.note.to_string()].as_str().unwrap())
            .collect();
        if *item == w.items[0] {
            assert_eq!(texts, ["two", "three"]);
        } else {
            assert_eq!(*item, w.items[3]);
            assert_eq!(texts, ["b"]);
        }
    }
    assert_eq!(marked(&server, &table).await, 2);
    let flagged = get_flip_item(&server, &w, w.items[0]).await;
    assert_eq!(
        flagged["flags"][0]["column"],
        w.group.to_string(),
        "{flagged}"
    );
}

#[tokio::test]
async fn flip_entry_ids_match_git_read() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 50).await;
    let w = flip_world(&server, false, &[vec!["alpha"], vec!["beta"], vec![]]).await;
    let state = server.app_state().await;
    let (status, body) = set_repeating(&server, &w, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    finish(&state).await;
    let before = entries(&server, &w).await;
    assert_eq!(before.len(), 2);

    // An item saved after the flip gets the same kind of id in the table and in Git.
    let saved = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(json!({
            "values": { (w.title.to_string()): "Late" },
            "groups": { (w.group.to_string()): [{
                "values": { (w.note.to_string()): "zeta" }, "groups": {}
            }] },
        })),
    )
    .await;
    // (The group is repeating now: a new item's entry gets a fresh id, which Git keeps.)
    assert_eq!(saved.0, StatusCode::CREATED, "{}", saved.1);
    let before = entries(&server, &w).await;

    // Lose the tables and rebuild them from Git: the same entries, with the same ids.
    let table = item_table(&server, w.list).await;
    let group = group_table(&server, &w).await.unwrap();
    for name in [&group, &table] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "drop table if exists {name} cascade"
        )))
        .execute(server.records_db().test_pool())
        .await
        .unwrap();
    }
    server::lists::reconcile::repair_list(&state, w.list)
        .await
        .unwrap();

    assert_eq!(entries(&server, &w).await, before);
}

#[tokio::test]
async fn flip_with_nested_group_is_refused() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let (note, outer, inner) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    new_column(&server, &root, note, "Note", text_kind()).await;
    let content_type = Uuid::new_v4();
    let nested = |repeating: bool| {
        json!({
            "id": outer,
            "name": "Outer",
            "repeating": repeating,
            "fields": [],
            "groups": [{
                "id": inner,
                "name": "Inner",
                "repeating": false,
                "fields": [field(note)],
                "groups": [],
            }],
        })
    };
    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type,
            "name": "Nested",
            "description": "",
            "parent": null,
            "fields": [],
            "groups": [nested(false)],
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{content_type}"),
        Some(json!({ "version": 1, "groups": [nested(true)] })),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "kind_change_not_yet");
    // Nothing was saved.
    let (_, types) = server.store().read_schema().unwrap();
    let stored = types
        .iter()
        .find(|record| record.id == content_type)
        .unwrap();
    assert_eq!(stored.version, 1);
    assert!(!stored.groups[0].repeating);
}

// ---- Fix round 1 for switching a group ----

#[tokio::test]
async fn an_abandoned_flip_does_not_block_the_next_one() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = flip_world(&server, false, &[vec!["alpha"], vec!["beta"], vec![]]).await;
    let state = server.app_state().await;

    // The flip starts, then the type asks for the group single again: the flip is given up.
    let (status, body) = set_repeating(&server, &w, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(group_migration_state(&server, w.list).await, "copying");
    let (status, body) = set_repeating(&server, &w, 2, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    finish(&state).await;
    assert_eq!(group_migration_state(&server, w.list).await, "failed");
    assert_eq!(group_table(&server, &w).await, None);

    // Asked for again, a new flip starts and completes.
    let (status, body) = set_repeating(&server, &w, 3, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(group_migration_state(&server, w.list).await, "copying");
    finish(&state).await;
    assert_eq!(group_migration_state(&server, w.list).await, "done");
    let found = entries(&server, &w).await;
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|entry| entry.2 == 0));
}

#[tokio::test]
async fn the_sweep_drops_what_a_failed_flip_left() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = flip_world(&server, false, &[vec!["alpha"], vec!["beta"]]).await;
    let state = server.app_state().await;
    let pool = server.records_db().test_pool().clone();
    let (status, body) = set_repeating(&server, &w, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let table: String = sqlx::query_scalar(
        "select target ->> 'table' from list_migrations where list_id = $1 and kind = 'group'",
    )
    .bind(w.list)
    .fetch_one(&pool)
    .await
    .unwrap();
    let exists = async || -> i64 {
        sqlx::query_scalar(
            "select count(*) from information_schema.tables \
             where table_schema = current_schema() and table_name = $1",
        )
        .bind(&table)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(exists().await, 1);

    // The flip fails (its rule cannot be read as it is), so the drop that comes with the failure
    // cannot run either: the new table stays.
    let rule: Value = sqlx::query_scalar(
        "select rule from list_migrations where list_id = $1 and kind = 'group'",
    )
    .bind(w.list)
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut broken = rule.clone();
    broken.as_object_mut().unwrap().remove("group_no");
    sqlx::query("update list_migrations set rule = $2 where list_id = $1 and kind = 'group'")
        .bind(w.list)
        .bind(&broken)
        .execute(&pool)
        .await
        .unwrap();
    advance(&state).await.unwrap();
    assert_eq!(group_migration_state(&server, w.list).await, "failed");
    assert_eq!(exists().await, 1, "the drop at failure could not run");

    // With the rule readable again, a later tick sweeps the leftover.
    sqlx::query("update list_migrations set rule = $2 where list_id = $1 and kind = 'group'")
        .bind(w.list)
        .bind(&rule)
        .execute(&pool)
        .await
        .unwrap();
    advance(&state).await.unwrap();
    assert_eq!(exists().await, 0);
    // The list is still served as it was.
    assert_eq!(group_table(&server, &w).await, None);
    let item = get_flip_item(&server, &w, w.items[0]).await;
    assert_eq!(
        item["item"]["groups"][w.group.to_string()][0]["values"][w.note.to_string()],
        "alpha",
        "{item}"
    );
}

#[tokio::test]
async fn an_item_saved_during_the_copy_with_an_empty_group_rebuilds_the_same() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = flip_world(
        &server,
        false,
        &[vec!["alpha"], vec!["beta"], vec!["gamma"]],
    )
    .await;
    let state = server.app_state().await;
    let (status, body) = set_repeating(&server, &w, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // During the copy: a new item whose group is empty, and one that has a value.
    let mut late = Vec::new();
    for (title, entries) in [
        ("Empty", json!([{ "values": {}, "groups": {} }])),
        (
            "Full",
            json!([{ "values": { (w.note.to_string()): "delta" }, "groups": {} }]),
        ),
    ] {
        let (status, saved) = call(
            &server,
            &w.root,
            Method::POST,
            &format!("/api/lists/{}/items", w.list),
            Some(json!({
                "values": { (w.title.to_string()): title },
                "groups": { (w.group.to_string()): entries },
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        late.push(Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap());
    }
    finish(&state).await;
    let before = entries(&server, &w).await;
    assert_eq!(before.len(), 4, "{before:?}");
    assert!(before.iter().all(|entry| entry.1 != late[0]));
    let read = |item: Value| item["item"]["groups"][w.group.to_string()].clone();
    assert_eq!(read(get_flip_item(&server, &w, late[0]).await), json!([]));

    // Lose the tables and rebuild from Git: the same entries, and the API read agrees.
    let table = item_table(&server, w.list).await;
    let group = group_table(&server, &w).await.unwrap();
    for name in [&group, &table] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "drop table if exists {name} cascade"
        )))
        .execute(server.records_db().test_pool())
        .await
        .unwrap();
    }
    server::lists::reconcile::repair_list(&state, w.list)
        .await
        .unwrap();
    assert_eq!(entries(&server, &w).await, before);
    assert_eq!(read(get_flip_item(&server, &w, late[0]).await), json!([]));
    assert_eq!(
        read(get_flip_item(&server, &w, late[1]).await)[0]["values"][w.note.to_string()],
        "delta"
    );
}

/// A derived type of `base` with a group of its own under the group `under`.
async fn derive_with_child_group(server: &Site, w: &FlipWorld, base: Uuid, under: Uuid) -> Uuid {
    let derived = Uuid::new_v4();
    let (status, body) = call(
        server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": derived,
            "name": "Tickets with parts",
            "description": "",
            "parent": base,
            "fields": [],
            "groups": [],
            "changes": [{
                "change": "add_group",
                "under": under,
                "group": {
                    "id": Uuid::new_v4(),
                    "name": "Parts",
                    "repeating": false,
                    "fields": [],
                    "groups": [],
                },
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    derived
}

#[tokio::test]
async fn a_flip_is_refused_when_a_derived_type_has_groups_inside_the_group() {
    let server = spawn_server().await;
    let w = flip_world(&server, false, &[vec!["alpha"]]).await;
    derive_with_child_group(&server, &w, w.content_type, w.group).await;

    let (status, body) = set_repeating(&server, &w, 1, true).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "kind_change_not_yet");
    assert_eq!(group_migration_count(&server, w.list).await, 0);
}

async fn group_migration_count(server: &Site, list: Uuid) -> i64 {
    sqlx::query_scalar("select count(*) from list_migrations where list_id = $1 and kind = 'group'")
        .bind(list)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn an_inherited_group_is_not_flipped_from_a_derived_type() {
    let server = spawn_server_config_without_workers(|_| {}).await;
    let w = flip_world(&server, false, &[vec!["alpha"]]).await;
    // A second list, of a type derived from the first with a field of its own.
    let derived = Uuid::new_v4();
    let extra = Uuid::new_v4();
    new_column(&server, &w.root, extra, "Extra", text_kind()).await;
    let (status, body) = call(
        &server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": derived,
            "name": "Tickets plus",
            "description": "",
            "parent": w.content_type,
            "fields": [],
            "groups": [],
            "changes": [{ "change": "add_field", "under": null, "field": field(extra) }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let site: String = sqlx::query_scalar("select site::text from lists where id = $1")
        .bind(w.list)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    let (status, list) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/sites/{site}/lists"),
        Some(json!({ "name": "Plus", "type": derived, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    let list = list["id"].as_str().unwrap().to_owned();
    let edits = json!([{ "edit": "set_repeating", "group": w.group, "repeating": true }]);

    // The check, the update of the derived type and a new type all refuse.
    let (status, body) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{list}/structure/check"),
        Some(json!({ "type_version": 1, "edits": edits })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "kind_change_not_yet");
    for save in [
        json!({ "update_type": {} }),
        json!({ "new_type": { "name": "Mine" } }),
    ] {
        let (status, body) = call(
            &server,
            &w.root,
            Method::PUT,
            &format!("/api/lists/{list}/structure"),
            Some(json!({ "type_version": 1, "edits": edits, "save": save })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "kind_change_not_yet");
    }
    assert_eq!(group_migration_count(&server, w.list).await, 0);
}

/// A personal view of the list showing the title and filtering on `note` containing `text`, with
/// the given sort keys.
async fn save_note_view(
    server: &Site,
    w: &FlipWorld,
    text: &str,
    sort: Value,
) -> (StatusCode, Uuid) {
    let view_id = Uuid::new_v4();
    let view = json!({
        "id": view_id,
        "name": "Notes",
        "parent": null,
        "columns": [{ "column": w.title, "width": null }],
        "filters": [{ "column": w.note, "condition": { "op": "contains", "text": text } }],
        "sort": sort,
        "page_size": 25,
        "mode": "table",
        "kanban": null,
        "pinned": [],
    });
    let (status, body) = call(
        server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/personal/{view_id}", w.list),
        Some(json!({ "view": view })),
    )
    .await;
    assert!(
        status == StatusCode::OK || status.is_client_error(),
        "{body}"
    );
    (status, view_id)
}

async fn stored_view(server: &Site, w: &FlipWorld) -> Value {
    let (status, views) = call(
        server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/views", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{views}");
    views
}

/// The items a query by the view answers, and how many clauses it dropped.
async fn by_view(server: &Site, w: &FlipWorld, view: &Value) -> (Vec<Value>, Value) {
    let (status, answer) = call(
        server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/query", w.list),
        Some(json!({ "view": view, "offset": 0, "limit": 25, "tz": "UTC" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let ids = answer["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].clone())
        .collect();
    (ids, answer["dropped"].clone())
}

#[tokio::test]
async fn a_view_filtering_on_a_repeating_groups_field_keeps_its_filter() {
    let server = spawn_server_config_without_workers(|_| {}).await;
    let w = flip_world(
        &server,
        true,
        &[vec!["alpha", "zed"], vec!["beta"], vec!["gamma", "alps"]],
    )
    .await;
    let (status, view) = save_note_view(&server, &w, "al", json!([])).await;
    assert_eq!(status, StatusCode::OK);
    let views = stored_view(&server, &w).await;
    assert_eq!(views["dropped"], json!([]), "{views}");
    assert_eq!(
        views["personal"][0]["view"]["filters"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (ids, dropped) = by_view(&server, &w, &json!(views["personal"][0]["view"]["id"])).await;
    let _ = view;
    assert_eq!(dropped, 0);
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert!(ids.contains(&json!(w.items[0])) && ids.contains(&json!(w.items[2])));
}

#[tokio::test]
async fn a_view_on_a_group_made_repeating_keeps_its_filter() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = flip_world(&server, false, &[vec!["alpha"], vec!["beta"], vec!["alps"]]).await;
    let state = server.app_state().await;
    // A sort on a field of a group is refused at save while the group is single (only fields of
    // the item sort), so only the filter is saved; the sort drop is pinned by the table-core test
    // `upgrading_a_view_keeps_a_group_filter_and_drops_a_group_sort`.
    let (status, _) = save_note_view(&server, &w, "al", json!([])).await;
    assert_eq!(status, StatusCode::OK);
    let before = stored_view(&server, &w).await;
    let view = before["personal"][0]["view"].clone();
    let (ids, _) = by_view(&server, &w, &view["id"]).await;
    assert_eq!(ids.len(), 2, "{ids:?}");

    let (status, body) = set_repeating(&server, &w, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    finish(&state).await;

    let after = stored_view(&server, &w).await;
    assert_eq!(after["dropped"], json!([]), "{after}");
    assert_eq!(
        after["personal"][0]["view"]["filters"], view["filters"],
        "{after}"
    );
    let (ids, dropped) = by_view(&server, &w, &view["id"]).await;
    assert_eq!(dropped, 0);
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert!(ids.contains(&json!(w.items[0])) && ids.contains(&json!(w.items[2])));
}

#[tokio::test]
async fn a_view_on_a_group_made_single_still_filters() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = flip_world(
        &server,
        true,
        &[
            vec!["alpha", "zed"],
            vec!["beta"],
            vec!["gamma", "alps"],
            vec!["zz", "alto"],
        ],
    )
    .await;
    let state = server.app_state().await;
    let (status, _) = save_note_view(&server, &w, "al", json!([])).await;
    assert_eq!(status, StatusCode::OK);
    let view = stored_view(&server, &w).await["personal"][0]["view"].clone();

    let (status, body) = set_repeating(&server, &w, 1, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    finish(&state).await;

    // Now only each item's first entry is the field's value.
    let (ids, dropped) = by_view(&server, &w, &view["id"]).await;
    assert_eq!(dropped, 0);
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert_eq!(ids[0], json!(w.items[0]));
}

#[tokio::test]
async fn the_check_refuses_what_a_derived_types_groups_would_refuse_on_save() {
    let server = spawn_server().await;
    let w = flip_world(&server, false, &[vec!["alpha"]]).await;
    derive_with_child_group(&server, &w, w.content_type, w.group).await;

    let (status, body) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/structure/check", w.list),
        Some(json!({
            "type_version": 1,
            "edits": [{ "edit": "set_repeating", "group": w.group, "repeating": true }],
        })),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "kind_change_not_yet");
}

// ---- Moving a column into or out of a repeating group (plan 3, Task 15) ----

/// A list whose type has a title, a group "Lines" with a text field `line`, and a text column
/// `note` at the item level or inside the group; one item for each of `rows`: its note and the
/// notes of its entries (`line` is "L<n>" for entry n).
struct MoveWorld {
    root: TestUser,
    list: Uuid,
    content_type: Uuid,
    group: Uuid,
    title: Uuid,
    note: Uuid,
    line: Uuid,
    items: Vec<Uuid>,
}

fn lines(group: Uuid, line: Uuid, note: Uuid, repeating: bool, with_note: bool) -> Value {
    let mut fields = vec![field(line)];
    if with_note {
        fields.push(field(note));
    }
    json!({
        "id": group,
        "name": "Lines",
        "repeating": repeating,
        "fields": fields,
        "groups": [],
    })
}

/// `rows` are `(item-level note, entry notes)`; when the note is in the group (`in_group`), the
/// item-level note is ignored.
async fn move_world(
    server: &Site,
    in_group: bool,
    repeating: bool,
    rows: &[(&str, Vec<&str>)],
) -> MoveWorld {
    let root = server.admin("Root").await;
    let site = make_site(server, &root).await;
    let (title, note, line, group) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    new_column(server, &root, title, "Title", text_kind()).await;
    new_column(server, &root, note, "Note", text_kind()).await;
    new_column(server, &root, line, "Line", text_kind()).await;
    let content_type = Uuid::new_v4();
    let fields = if in_group {
        vec![field(title)]
    } else {
        vec![field(title), field(note)]
    };
    let (status, body) = call(
        server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type,
            "name": "Tickets",
            "description": "",
            "parent": null,
            "fields": fields,
            "groups": [lines(group, line, note, repeating, in_group)],
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, list) = call(
        server,
        &root,
        Method::POST,
        &format!("/api/sites/{site}/lists"),
        Some(json!({ "name": "Tickets", "type": content_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    let list = Uuid::parse_str(list["id"].as_str().unwrap()).unwrap();
    let mut items = Vec::new();
    for (index, (item_note, entry_notes)) in rows.iter().enumerate() {
        let entries: Vec<Value> = entry_notes
            .iter()
            .enumerate()
            .map(|(at, text)| {
                let mut values = json!({ (line.to_string()): format!("L{at}") });
                if in_group && !text.is_empty() {
                    values[note.to_string()] = json!(text);
                }
                json!({ "values": values, "groups": {} })
            })
            .collect();
        let mut values = json!({ (title.to_string()): format!("Ticket {index}") });
        if !in_group && !item_note.is_empty() {
            values[note.to_string()] = json!(item_note);
        }
        let (status, saved) = call(
            server,
            &root,
            Method::POST,
            &format!("/api/lists/{list}/items"),
            Some(json!({ "values": values, "groups": { (group.to_string()): entries } })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        items.push(Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap());
    }
    MoveWorld {
        root,
        list,
        content_type,
        group,
        title,
        note,
        line,
        items,
    }
}

/// Moves `note` into the group (`into`), or out to the item, by changing the type.
async fn move_note(server: &Site, w: &MoveWorld, version: u32, into: bool) -> (StatusCode, Value) {
    let fields = if into {
        vec![field(w.title)]
    } else {
        vec![field(w.title), field(w.note)]
    };
    call(
        server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": version,
            "fields": fields,
            "groups": [lines(w.group, w.line, w.note, true, into)],
        })),
    )
    .await
}

/// `(item, position, line, note)` of every entry in the group's table, by item and position.
async fn group_notes(
    server: &Site,
    w: &MoveWorld,
) -> Vec<(Uuid, i32, Option<String>, Option<String>)> {
    let table: String = sqlx::query_scalar(
        "select physical from list_group_map where list_id = $1 and group_id = $2",
    )
    .bind(w.list)
    .bind(w.group)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    let line = physical(server, w.list, w.line).await.unwrap();
    let note = physical(server, w.list, w.note).await.unwrap();
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select item_id, pos, {line}::text, {note}::text from {table} order by item_id, pos, id"
    )))
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn move_into_repeating_uses_first_entry() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = move_world(
        &server,
        false,
        true,
        &[
            ("first", vec!["", ""]),
            ("alone", vec![]),
            ("", vec![]),
            ("solo", vec![""]),
            ("", vec![""]),
        ],
    )
    .await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;
    let old_physical = physical(&server, w.list, w.note).await.unwrap();

    let (status, body) = move_note(&server, &w, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(group_migration_state(&server, w.list).await, "copying");
    finish(&state).await;

    assert_eq!(group_migration_state(&server, w.list).await, "done");
    // The item table no longer holds the column; the group's table does.
    assert!(!table_columns(&server, &table).await.contains(&old_physical));
    let found = group_notes(&server, &w).await;
    let of = |index: usize| -> Vec<(i32, Option<String>, Option<String>)> {
        found
            .iter()
            .filter(|(item, ..)| *item == w.items[index])
            .map(|(_, pos, line, note)| (*pos, line.clone(), note.clone()))
            .collect()
    };
    let text = |value: &str| Some(value.to_owned());
    // The value goes to the first entry only.
    assert_eq!(
        of(0),
        [(0, text("L0"), text("first")), (1, text("L1"), None)]
    );
    // An item with no entry and a value gets one, with the id the copy of a group gives.
    assert_eq!(of(1), [(0, None, text("alone"))]);
    let group = sqlx::query_scalar::<_, String>(
        "select physical from list_group_map where list_id = $1 and group_id = $2",
    )
    .bind(w.list)
    .bind(w.group)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    let made: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select id from {group} where item_id = $1"
    )))
    .bind(w.items[1])
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap();
    assert_eq!(made, [records::flip_entry_id(w.items[1], w.group)]);
    // No value and no entry: still none. An entry with no value stays without one.
    assert_eq!(of(2), []);
    assert_eq!(of(3), [(0, text("L0"), text("solo"))]);
    assert_eq!(of(4), [(0, text("L0"), None)]);
    assert_eq!(flags(&server, w.list).await, Vec::new());

    // Read through the API: the value is in the first entry now.
    let (status, item) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{}", w.list, w.items[1]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{item}");
    assert_eq!(
        item["item"]["groups"][w.group.to_string()][0]["values"][w.note.to_string()],
        "alone",
        "{item}"
    );
}

#[tokio::test]
async fn move_out_of_repeating_flags_differing_entries() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = move_world(
        &server,
        true,
        true,
        &[
            ("", vec!["one", "two"]),
            ("", vec!["same", "same", ""]),
            ("", vec!["", "late"]),
            ("", vec![]),
            ("", vec!["solo"]),
        ],
    )
    .await;
    let state = server.app_state().await;
    let table = item_table(&server, w.list).await;
    let group = sqlx::query_scalar::<_, String>(
        "select physical from list_group_map where list_id = $1 and group_id = $2",
    )
    .bind(w.list)
    .bind(w.group)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    let old_physical = physical(&server, w.list, w.note).await.unwrap();
    assert!(table_columns(&server, &group).await.contains(&old_physical));

    let (status, body) = move_note(&server, &w, 1, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    finish(&state).await;

    assert_eq!(group_migration_state(&server, w.list).await, "done");
    // The group's table lost the column; the item table has it, with the first entry's value.
    assert!(!table_columns(&server, &group).await.contains(&old_physical));
    let column = physical(&server, w.list, w.note).await.unwrap();
    let values = column_values(&server, &table, &column).await;
    let text = |value: &str| Some(value.to_owned());
    assert_eq!(values[&w.items[0]], text("one"));
    assert_eq!(values[&w.items[1]], text("same"));
    assert_eq!(values[&w.items[2]], None);
    assert_eq!(values[&w.items[3]], None);
    assert_eq!(values[&w.items[4]], text("solo"));
    // The entries went on being entries, with their other fields.
    let entries: i64 =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {group}")))
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap();
    assert_eq!(entries, 8);

    // An item whose other entries hold a different value that is not empty is flagged on the
    // field, with those values as the old value; one whose entries agree or are empty is not.
    let found = flags(&server, w.list).await;
    assert_eq!(found.len(), 2, "{found:?}");
    for (item, column, reason, old) in &found {
        assert_eq!((*column, reason.as_str()), (w.note, "unconverted"));
        if *item == w.items[0] {
            assert_eq!(old.as_ref().unwrap(), &json!(["two"]));
        } else {
            assert_eq!(*item, w.items[2]);
            assert_eq!(old.as_ref().unwrap(), &json!(["late"]));
        }
    }
    assert_eq!(marked(&server, &table).await, 2);
}

/// Changes the type of a move world: the note at the item level or in the group, the group
/// repeating or single, the note read-only or not.
async fn retype(
    server: &Site,
    w: &MoveWorld,
    version: u32,
    note_in_group: bool,
    repeating: bool,
    read_only: bool,
) -> (StatusCode, Value) {
    let mut note = field(w.note);
    note["read_only"] = json!(read_only);
    let mut fields = vec![field(w.title)];
    let mut group_fields = vec![field(w.line)];
    if note_in_group {
        group_fields.push(note);
    } else {
        fields.push(note);
    }
    call(
        server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": version,
            "fields": fields,
            "groups": [{
                "id": w.group,
                "name": "Lines",
                "repeating": repeating,
                "fields": group_fields,
                "groups": [],
            }],
        })),
    )
    .await
}

async fn get_move_item(server: &Site, w: &MoveWorld, item: Uuid) -> Value {
    let (status, body) = call(
        server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Saves the item as the page does (what it was read as), after `change`.
async fn put_whole(
    server: &Site,
    w: &MoveWorld,
    item: Uuid,
    change: impl FnOnce(&mut Value),
) -> (StatusCode, Value) {
    let got = get_move_item(server, w, item).await;
    let mut body = json!({
        "values": got["item"]["values"],
        "groups": got["item"]["groups"],
        "version": got["version"],
    });
    change(&mut body);
    call(
        server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(body),
    )
    .await
}

/// Changes the title of the item only.
async fn patch_title(server: &Site, w: &MoveWorld, item: Uuid, title: &str) {
    let got = get_move_item(server, w, item).await;
    let (status, body) = call(
        server,
        &w.root,
        Method::PATCH,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "version": got["version"],
            "values": { (w.title.to_string()): title },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Where the API shows the note of the item: in the item's values, or in the first entry of the
/// group.
fn shown_note(read: &Value, w: &MoveWorld, in_group: bool) -> Value {
    if in_group {
        read["item"]["groups"][w.group.to_string()][0]["values"][w.note.to_string()].clone()
    } else {
        read["item"]["values"][w.note.to_string()].clone()
    }
}

async fn lose_item_table_and_repair(server: &Site, w: &MoveWorld) {
    let state = server.app_state().await;
    let table = item_table(server, w.list).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop table if exists {table} cascade"
    )))
    .execute(server.records_db().test_pool())
    .await
    .unwrap();
    server::lists::reconcile::repair_list(&state, w.list)
        .await
        .unwrap();
}

/// A field moved between the item and a single group, or the other way: one table, so nothing is
/// copied. Git still holds the value under the old container; every read, save and rebuild must
/// find it where the field is now.
async fn metadata_move_keeps_values(into: bool) {
    let server = spawn_server_config_without_workers(|_| {}).await;
    let rows: Vec<(&str, Vec<&str>)> = if into {
        vec![("kept", vec![]), ("other", vec![]), ("", vec![])]
    } else {
        vec![("", vec!["kept"]), ("", vec!["other"]), ("", vec![])]
    };
    let w = move_world(&server, !into, false, &rows).await;
    let table = item_table(&server, w.list).await;
    let column = physical(&server, w.list, w.note).await.unwrap();
    let before = column_values(&server, &table, &column).await;
    assert_eq!(before[&w.items[0]].as_deref(), Some("kept"));

    let (status, body) = retype(&server, &w, 1, into, false, false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    // No migration, no new column: the value stays where it is.
    let migrations: i64 =
        sqlx::query_scalar("select count(*) from list_migrations where list_id = $1")
            .bind(w.list)
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap();
    assert_eq!(migrations, 0);
    assert_eq!(physical(&server, w.list, w.note).await.unwrap(), column);
    assert_eq!(column_values(&server, &table, &column).await, before);
    // The API shows it where the field is now.
    let read = get_move_item(&server, &w, w.items[0]).await;
    assert_eq!(shown_note(&read, &w, into), json!("kept"), "{read}");
    // The page saves the item as it read it: the value stays.
    let (status, saved) = put_whole(&server, &w, w.items[0], |_| {}).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(column_values(&server, &table, &column).await, before);
    assert_eq!(shown_note(&saved, &w, into), json!("kept"), "{saved}");
    // So does a save of another field only.
    patch_title(&server, &w, w.items[1], "Changed").await;
    assert_eq!(column_values(&server, &table, &column).await, before);
    // A rebuild from Git (item 1 was changed and item 0 saved, so Git holds both ways) gives the
    // same table, and the same read.
    lose_item_table_and_repair(&server, &w).await;
    let (table, column) = (
        item_table(&server, w.list).await,
        physical(&server, w.list, w.note).await.unwrap(),
    );
    assert_eq!(column_values(&server, &table, &column).await, before);
    for (item, shown) in [(0, "kept"), (1, "other")] {
        let read = get_move_item(&server, &w, w.items[item]).await;
        assert_eq!(shown_note(&read, &w, into), json!(shown), "{read}");
    }
}

#[tokio::test]
async fn move_into_single_group_is_metadata_only() {
    metadata_move_keeps_values(true).await;
}

#[tokio::test]
async fn move_out_of_single_group_is_metadata_only() {
    metadata_move_keeps_values(false).await;
}

#[tokio::test]
async fn a_rebuild_of_an_item_never_saved_after_a_metadata_move_finds_its_value() {
    // Item 2 is never saved after the move: only Git (old container) and the table hold it.
    let server = spawn_server_config_without_workers(|_| {}).await;
    let w = move_world(
        &server,
        false,
        false,
        &[("kept", vec![]), ("", vec![]), ("never saved", vec![])],
    )
    .await;
    let table = item_table(&server, w.list).await;
    let column = physical(&server, w.list, w.note).await.unwrap();
    let before = column_values(&server, &table, &column).await;
    let (status, body) = retype(&server, &w, 1, true, false, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    lose_item_table_and_repair(&server, &w).await;

    let (table, column) = (
        item_table(&server, w.list).await,
        physical(&server, w.list, w.note).await.unwrap(),
    );
    assert_eq!(column_values(&server, &table, &column).await, before);
    let read = get_move_item(&server, &w, w.items[2]).await;
    assert_eq!(shown_note(&read, &w, true), json!("never saved"), "{read}");
}

#[tokio::test]
async fn a_rebuild_of_an_item_never_saved_after_a_move_out_of_a_single_group_finds_its_value() {
    let server = spawn_server_config_without_workers(|_| {}).await;
    let w = move_world(
        &server,
        true,
        false,
        &[("", vec!["kept"]), ("", vec![]), ("", vec!["never saved"])],
    )
    .await;
    let table = item_table(&server, w.list).await;
    let column = physical(&server, w.list, w.note).await.unwrap();
    let before = column_values(&server, &table, &column).await;
    let (status, body) = retype(&server, &w, 1, false, false, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    lose_item_table_and_repair(&server, &w).await;

    let (table, column) = (
        item_table(&server, w.list).await,
        physical(&server, w.list, w.note).await.unwrap(),
    );
    assert_eq!(column_values(&server, &table, &column).await, before);
    let read = get_move_item(&server, &w, w.items[2]).await;
    assert_eq!(shown_note(&read, &w, false), json!("never saved"), "{read}");
}

/// Restoring a revision from before a move brings the old value back where the field is now.
async fn restore_a_pre_move_revision(repeating: bool) {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let entries = if repeating { vec!["", ""] } else { vec![] };
    let w = move_world(&server, false, repeating, &[("kept", entries)]).await;
    let state = server.app_state().await;
    let old = get_move_item(&server, &w, w.items[0]).await["version"].clone();
    let (status, body) = retype(&server, &w, 1, true, repeating, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    finish(&state).await;
    // The value is changed in its new place.
    let (status, saved) = put_whole(&server, &w, w.items[0], |body| {
        body["groups"][w.group.to_string()][0]["values"][w.note.to_string()] = json!("changed");
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(shown_note(&saved, &w, true), json!("changed"), "{saved}");

    let (status, restored) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items/{}/restore", w.list, w.items[0]),
        Some(json!({ "from": old, "version": saved["version"] })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["unchanged"], false, "{restored}");
    assert_eq!(shown_note(&restored, &w, true), json!("kept"), "{restored}");
    let read = get_move_item(&server, &w, w.items[0]).await;
    assert_eq!(shown_note(&read, &w, true), json!("kept"), "{read}");
    // The table agrees with Git: now, and after a rebuild.
    let table_value = async |server: &Site| -> Vec<Option<String>> {
        if repeating {
            group_notes(server, &w)
                .await
                .into_iter()
                .map(|(.., note)| note)
                .collect()
        } else {
            let table = item_table(server, w.list).await;
            let column = physical(server, w.list, w.note).await.unwrap();
            vec![column_values(server, &table, &column).await[&w.items[0]].clone()]
        }
    };
    let now = table_value(&server).await;
    assert_eq!(now[0].as_deref(), Some("kept"), "{now:?}");
    lose_item_table_and_repair(&server, &w).await;
    assert_eq!(table_value(&server).await, now);
}

#[tokio::test]
async fn restoring_a_revision_from_before_a_move_into_a_single_group_brings_the_value_back() {
    restore_a_pre_move_revision(false).await;
}

#[tokio::test]
async fn restoring_a_revision_from_before_a_move_into_a_repeating_group_brings_the_value_back() {
    restore_a_pre_move_revision(true).await;
}

/// A read-only field that moved keeps its value on the next save of the item, whatever else the
/// save changes (the save reads the item as it is now, not as Git holds it).
async fn read_only_field_survives_a_move(into: bool) {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let rows: Vec<(&str, Vec<&str>)> = if into {
        vec![("first", vec!["", ""]), ("alone", vec![]), ("", vec![])]
    } else {
        vec![("", vec!["one", "two"]), ("", vec!["solo"]), ("", vec![])]
    };
    let w = move_world(&server, !into, true, &rows).await;
    let state = server.app_state().await;
    // The note is read-only where it is; then it moves.
    let (status, body) = retype(&server, &w, 1, !into, true, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = retype(&server, &w, 2, into, true, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    finish(&state).await;
    assert_eq!(group_migration_state(&server, w.list).await, "done");

    // A save of the title only, and a save of the whole item as the page makes it.
    patch_title(&server, &w, w.items[0], "Patched").await;
    let (status, saved) = put_whole(&server, &w, w.items[1], |body| {
        body["values"][w.title.to_string()] = json!("Whole");
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");

    let (first, second) = if into {
        ("first", "alone")
    } else {
        ("one", "solo")
    };
    for (item, text) in [(0, first), (1, second)] {
        let read = get_move_item(&server, &w, w.items[item]).await;
        assert_eq!(shown_note(&read, &w, into), json!(text), "{read}");
    }
    if into {
        let found = group_notes(&server, &w).await;
        let of = |item: Uuid| -> Vec<Option<String>> {
            found
                .iter()
                .filter(|(at, ..)| *at == item)
                .map(|(.., note)| note.clone())
                .collect()
        };
        assert_eq!(of(w.items[0]), [Some("first".to_owned()), None]);
        assert_eq!(of(w.items[1]), [Some("alone".to_owned())]);
    } else {
        let table = item_table(&server, w.list).await;
        let column = physical(&server, w.list, w.note).await.unwrap();
        let values = column_values(&server, &table, &column).await;
        assert_eq!(values[&w.items[0]].as_deref(), Some("one"));
        assert_eq!(values[&w.items[1]].as_deref(), Some("solo"));
    }
}

#[tokio::test]
async fn a_read_only_field_moved_into_a_repeating_group_keeps_its_value_on_save() {
    read_only_field_survives_a_move(true).await;
}

#[tokio::test]
async fn a_read_only_field_moved_out_of_a_repeating_group_keeps_its_value_on_save() {
    read_only_field_survives_a_move(false).await;
}

/// Makes the save of an item fail its check against the migrations it was made with: a trigger on
/// the item table switches the list's group migration (to dropping) in the save's own transaction,
/// as a switch that lands between the save reading the migrations and writing would.
async fn switch_during_the_next_save(server: &Site, w: &MoveWorld) {
    let table = item_table(server, w.list).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create function move_race_{table}() returns trigger language plpgsql as $$ \
         begin update list_migrations set state = 'dropping' \
         where list_id = '{}' and kind = 'group'; return new; end $$",
        w.list
    )))
    .execute(server.records_db().test_pool())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create trigger move_race_{table} before insert or update on {table} \
         for each row execute function move_race_{table}()"
    )))
    .execute(server.records_db().test_pool())
    .await
    .unwrap();
}

/// A save during the copy of a move (the list still serves the old shape) writes the value to both
/// shapes; a save that a switch overtakes is refused, and taken back.
async fn saves_during_the_copy(into: bool) {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let rows: Vec<(&str, Vec<&str>)> = if into {
        vec![("first", vec!["", ""]), ("", vec![]), ("kept", vec![])]
    } else {
        vec![("", vec!["one", "two"]), ("", vec![]), ("", vec!["kept"])]
    };
    let w = move_world(&server, !into, true, &rows).await;
    let state = server.app_state().await;
    let (status, body) = retype(&server, &w, 1, into, true, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(group_migration_state(&server, w.list).await, "copying");

    let new_item = |title: &str, note: Option<&str>, entries: Vec<&str>| {
        let entries: Vec<Value> = entries
            .iter()
            .enumerate()
            .map(|(at, text)| {
                let mut values = json!({ (w.line.to_string()): format!("N{at}") });
                if into {
                    // (the old shape: the note is not in the entries)
                    let _ = text;
                } else if !text.is_empty() {
                    values[w.note.to_string()] = json!(text);
                }
                json!({ "values": values, "groups": {} })
            })
            .collect();
        let mut values = json!({ (w.title.to_string()): title });
        if let (true, Some(note)) = (into, note) {
            values[w.note.to_string()] = json!(note);
        }
        json!({ "values": values, "groups": { (w.group.to_string()): entries } })
    };
    // A new item during the copy: with no entry and a value (into), with entries (out).
    let mut late = Vec::new();
    let made = if into {
        vec![
            new_item("No entry", Some("late"), vec![]),
            new_item("With entry", Some("with"), vec!["x"]),
            new_item("No value", None, vec![]),
        ]
    } else {
        vec![
            new_item("Two", None, vec!["a", "b"]),
            new_item("One", None, vec!["solo2"]),
            new_item("None", None, vec![]),
        ]
    };
    for body in made {
        let (status, saved) = call(
            &server,
            &w.root,
            Method::POST,
            &format!("/api/lists/{}/items", w.list),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        late.push(Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap());
    }
    // An old item changed during the copy.
    let (status, saved) = put_whole(&server, &w, w.items[0], |body| {
        if into {
            body["values"][w.note.to_string()] = json!("changed");
        } else {
            body["groups"][w.group.to_string()][0]["values"][w.note.to_string()] = json!("uno");
            body["groups"][w.group.to_string()][1]["values"][w.note.to_string()] = json!("dos");
        }
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");

    finish(&state).await;
    assert_eq!(group_migration_state(&server, w.list).await, "done");

    if into {
        let found = group_notes(&server, &w).await;
        let notes = |item: Uuid| -> Vec<Option<String>> {
            found
                .iter()
                .filter(|(at, ..)| *at == item)
                .map(|(.., note)| note.clone())
                .collect()
        };
        assert_eq!(notes(w.items[0]), [Some("changed".to_owned()), None]);
        assert_eq!(notes(late[0]), [Some("late".to_owned())]);
        assert_eq!(notes(late[1]), [Some("with".to_owned())]);
        assert_eq!(notes(late[2]), Vec::<Option<String>>::new());
        // The entry made for the item with none has the id the copy would give it.
        let group = sqlx::query_scalar::<_, String>(
            "select physical from list_group_map where list_id = $1 and group_id = $2",
        )
        .bind(w.list)
        .bind(w.group)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
        let made: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select id from {group} where item_id = $1"
        )))
        .bind(late[0])
        .fetch_all(server.records_db().test_pool())
        .await
        .unwrap();
        assert_eq!(made, [records::flip_entry_id(late[0], w.group)]);
    } else {
        let table = item_table(&server, w.list).await;
        let column = physical(&server, w.list, w.note).await.unwrap();
        let values = column_values(&server, &table, &column).await;
        assert_eq!(values[&w.items[0]].as_deref(), Some("uno"));
        assert_eq!(values[&late[0]].as_deref(), Some("a"));
        assert_eq!(values[&late[1]].as_deref(), Some("solo2"));
        assert_eq!(values[&late[2]], None);
        // The item whose other entry differs is flagged, as the copy flags one.
        let found = flags(&server, w.list).await;
        let flagged: Vec<(Uuid, Option<Value>)> = found
            .iter()
            .filter(|(_, column, ..)| *column == w.note)
            .map(|(item, _, _, old)| (*item, old.clone()))
            .collect();
        assert!(
            flagged.contains(&(w.items[0], Some(json!(["dos"])))),
            "{found:?}"
        );
        assert!(
            flagged.contains(&(late[0], Some(json!(["b"])))),
            "{found:?}"
        );
        assert_eq!(flagged.len(), 2, "{found:?}");
    }
}

#[tokio::test]
async fn saves_during_the_copy_of_a_move_into_a_group_write_both_shapes() {
    saves_during_the_copy(true).await;
}

#[tokio::test]
async fn saves_during_the_copy_of_a_move_out_of_a_group_write_both_shapes() {
    saves_during_the_copy(false).await;
}

async fn a_save_overtaken_by_the_switch_is_refused(into: bool) {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let rows: Vec<(&str, Vec<&str>)> = if into {
        vec![("first", vec![""])]
    } else {
        vec![("", vec!["one"])]
    };
    let w = move_world(&server, !into, true, &rows).await;
    let (status, body) = retype(&server, &w, 1, into, true, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(group_migration_state(&server, w.list).await, "copying");
    switch_during_the_next_save(&server, &w).await;

    let (status, body) = put_whole(&server, &w, w.items[0], |body| {
        body["values"][w.title.to_string()] = json!("Overtaken");
    })
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "structure_pending");
    // Taken back: the title is the old one.
    let read = get_move_item(&server, &w, w.items[0]).await;
    assert_eq!(read["item"]["values"][w.title.to_string()], "Ticket 0");
}

#[tokio::test]
async fn a_save_overtaken_by_the_switch_of_a_move_into_a_group_is_refused() {
    a_save_overtaken_by_the_switch_is_refused(true).await;
}

#[tokio::test]
async fn a_save_overtaken_by_the_switch_of_a_move_out_of_a_group_is_refused() {
    a_save_overtaken_by_the_switch_is_refused(false).await;
}

/// A world with a single group "Details" (a note) and a repeating group "Lines" (a line), both
/// directly under the item.
struct TwoGroups {
    root: TestUser,
    list: Uuid,
    content_type: Uuid,
    title: Uuid,
    note: Uuid,
    line: Uuid,
    single: Uuid,
    lines: Uuid,
    items: Vec<Uuid>,
}

fn two_groups(w: &TwoGroups, note_in_lines: bool) -> Value {
    let (mut single_fields, mut line_fields) = (vec![], vec![field(w.line)]);
    if note_in_lines {
        line_fields.push(field(w.note));
    } else {
        single_fields.push(field(w.note));
    }
    json!([
        { "id": w.single, "name": "Details", "repeating": false, "fields": single_fields, "groups": [] },
        { "id": w.lines, "name": "Lines", "repeating": true, "fields": line_fields, "groups": [] },
    ])
}

async fn two_group_world(
    server: &Site,
    note_in_lines: bool,
    rows: &[(&str, Vec<&str>)],
) -> TwoGroups {
    let root = server.admin("Root").await;
    let site = make_site(server, &root).await;
    let mut w = TwoGroups {
        root,
        list: Uuid::nil(),
        content_type: Uuid::new_v4(),
        title: Uuid::new_v4(),
        note: Uuid::new_v4(),
        line: Uuid::new_v4(),
        single: Uuid::new_v4(),
        lines: Uuid::new_v4(),
        items: Vec::new(),
    };
    for (id, name) in [(w.title, "Title"), (w.note, "Note"), (w.line, "Line")] {
        new_column(server, &w.root, id, name, text_kind()).await;
    }
    let (status, body) = call(
        server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": w.content_type,
            "name": "Tickets",
            "description": "",
            "parent": null,
            "fields": [field(w.title)],
            "groups": two_groups(&w, note_in_lines),
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, list) = call(
        server,
        &w.root,
        Method::POST,
        &format!("/api/sites/{site}/lists"),
        Some(json!({ "name": "Tickets", "type": w.content_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    w.list = Uuid::parse_str(list["id"].as_str().unwrap()).unwrap();
    for (index, (single_note, entry_notes)) in rows.iter().enumerate() {
        let entries: Vec<Value> = entry_notes
            .iter()
            .enumerate()
            .map(|(at, text)| {
                let mut values = json!({ (w.line.to_string()): format!("L{at}") });
                if note_in_lines && !text.is_empty() {
                    values[w.note.to_string()] = json!(text);
                }
                json!({ "values": values, "groups": {} })
            })
            .collect();
        let mut single = Vec::new();
        if !note_in_lines && !single_note.is_empty() {
            single.push(json!({ "values": { (w.note.to_string()): single_note }, "groups": {} }));
        }
        let (status, saved) = call(
            server,
            &w.root,
            Method::POST,
            &format!("/api/lists/{}/items", w.list),
            Some(json!({
                "values": { (w.title.to_string()): format!("Ticket {index}") },
                "groups": {
                    (w.single.to_string()): single,
                    (w.lines.to_string()): entries,
                },
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        w.items
            .push(Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap());
    }
    w
}

async fn retype_two(
    server: &Site,
    w: &TwoGroups,
    version: u32,
    note_in_lines: bool,
) -> (StatusCode, Value) {
    call(
        server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": version,
            "fields": [field(w.title)],
            "groups": two_groups(w, note_in_lines),
        })),
    )
    .await
}

/// Ruling 39: a field in a single group directly under the item is item-level for moves: it moves
/// into a repeating group, and out of one into the single group, as it would to the item itself.
#[tokio::test]
async fn a_field_moves_between_a_single_group_and_a_repeating_group() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 2).await;
    let w = two_group_world(
        &server,
        false,
        &[("first", vec!["", ""]), ("alone", vec![]), ("", vec![])],
    )
    .await;
    let state = server.app_state().await;
    let notes = async |server: &Site| -> Vec<(Uuid, i32, Option<String>)> {
        let table: String = sqlx::query_scalar(
            "select physical from list_group_map where list_id = $1 and group_id = $2",
        )
        .bind(w.list)
        .bind(w.lines)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
        let note = physical(server, w.list, w.note).await.unwrap();
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select item_id, pos, {note}::text from {table} order by item_id, pos, id"
        )))
        .fetch_all(server.records_db().test_pool())
        .await
        .unwrap()
    };

    // Single group -> repeating group.
    let (status, body) = retype_two(&server, &w, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(group_migration_state(&server, w.list).await, "copying");
    finish(&state).await;
    let found = notes(&server).await;
    let of = |item: Uuid| -> Vec<Option<String>> {
        found
            .iter()
            .filter(|(at, ..)| *at == item)
            .map(|(.., note)| note.clone())
            .collect()
    };
    assert_eq!(of(w.items[0]), [Some("first".to_owned()), None]);
    assert_eq!(of(w.items[1]), [Some("alone".to_owned())]);
    assert_eq!(of(w.items[2]), Vec::<Option<String>>::new());
    let read = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{}", w.list, w.items[1]),
        None,
    )
    .await
    .1;
    assert_eq!(
        read["item"]["groups"][w.lines.to_string()][0]["values"][w.note.to_string()],
        "alone",
        "{read}"
    );

    // Repeating group -> single group: the first entry's value goes to the single group.
    let (status, body) = retype_two(&server, &w, 2, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    finish(&state).await;
    let table = {
        let number: i32 = sqlx::query_scalar("select table_no from lists where id = $1")
            .bind(w.list)
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap();
        format!("lt_{number}")
    };
    let column = physical(&server, w.list, w.note).await.unwrap();
    let values = column_values(&server, &table, &column).await;
    assert_eq!(values[&w.items[0]].as_deref(), Some("first"));
    assert_eq!(values[&w.items[1]].as_deref(), Some("alone"));
    assert_eq!(values[&w.items[2]], None);
    let read = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{}", w.list, w.items[0]),
        None,
    )
    .await
    .1;
    assert_eq!(
        read["item"]["groups"][w.single.to_string()][0]["values"][w.note.to_string()],
        "first",
        "{read}"
    );
}

#[tokio::test]
async fn a_move_edit_through_the_list_structure_moves_the_values() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 5).await;
    let w = move_world(
        &server,
        true,
        true,
        &[("", vec!["one", "two"]), ("", vec!["solo"]), ("", vec![])],
    )
    .await;
    let state = server.app_state().await;
    let edits = json!([{ "edit": "move_field", "column": w.note, "to": null }]);

    // The check says how many items the move flags.
    let (status, checked) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/structure/check", w.list),
        Some(json!({ "type_version": 1, "edits": edits })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{checked}");
    assert_eq!(checked["moves"][0]["column"], w.note.to_string());
    assert_eq!(checked["moves"][0]["into"], false);
    assert_eq!(checked["moves"][0]["differing"], 1, "{checked}");
    assert_eq!(
        checked["moves"][0]["sample"][0]["item"],
        w.items[0].to_string()
    );

    let (status, saved) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/structure", w.list),
        Some(json!({ "type_version": 1, "edits": edits, "save": { "update_type": {} } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    finish(&state).await;
    assert_eq!(group_migration_state(&server, w.list).await, "done");
    let table = item_table(&server, w.list).await;
    let column = physical(&server, w.list, w.note).await.unwrap();
    let values = column_values(&server, &table, &column).await;
    assert_eq!(values[&w.items[0]].as_deref(), Some("one"));
    assert_eq!(values[&w.items[1]].as_deref(), Some("solo"));
    assert_eq!(flags(&server, w.list).await.len(), 1);

    // And back into the group: the value goes to the first entry.
    let (status, saved) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/structure", w.list),
        Some(json!({
            "type_version": 2,
            "edits": [{ "edit": "move_field", "column": w.note, "to": w.group }],
            "save": { "update_type": {} },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    finish(&state).await;
    let found = group_notes(&server, &w).await;
    let note_of = |item: Uuid| -> Vec<Option<String>> {
        found
            .iter()
            .filter(|(at, ..)| *at == item)
            .map(|(.., note)| note.clone())
            .collect()
    };
    assert_eq!(note_of(w.items[0]), [Some("one".to_owned()), None]);
    assert_eq!(note_of(w.items[1]), [Some("solo".to_owned())]);
}

#[tokio::test]
async fn a_move_into_a_group_with_a_group_inside_is_refused() {
    let server = spawn_server().await;
    let w = move_world(&server, false, true, &[("kept", vec![])]).await;
    derive_with_child_group_of(&server, &w, w.content_type, w.group).await;

    let (status, body) = move_note(&server, &w, 1, true).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "kind_change_not_yet");
    assert_eq!(group_migration_count(&server, w.list).await, 0);

    // The check refuses the same edit.
    let (status, body) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/structure/check", w.list),
        Some(json!({
            "type_version": 1,
            "edits": [{ "edit": "move_field", "column": w.note, "to": w.group }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "kind_change_not_yet");
}

async fn derive_with_child_group_of(server: &Site, w: &MoveWorld, base: Uuid, under: Uuid) -> Uuid {
    let derived = Uuid::new_v4();
    let (status, body) = call(
        server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": derived,
            "name": "Tickets with parts",
            "description": "",
            "parent": base,
            "fields": [],
            "groups": [],
            "changes": [{
                "change": "add_group",
                "under": under,
                "group": {
                    "id": Uuid::new_v4(),
                    "name": "Parts",
                    "repeating": false,
                    "fields": [],
                    "groups": [],
                },
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    derived
}
