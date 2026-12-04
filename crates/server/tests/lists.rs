//! Lists as site nodes over HTTP: creation and permissions, independent Git refs, physical
//! tables and type propagation, hostile display names, and the tree recycle-bin rules.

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

/// Tests that hold a snapshot or a table lock open make every concurrent index build in the
/// shared database wait out its two-second lock timeout, which can push a create past the
/// client's timeout. They run alone; tests whose lists build indexes share the read side.
static DATABASE_WIDE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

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

async fn create_site(server: &Site, admin: &TestUser, name: &str) -> String {
    let (status, body) = call(
        server,
        admin,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_owned()
}

async fn grant(server: &Site, admin: &TestUser, node: &str, user: &TestUser, role: &str) {
    let (status, body) = call(
        server,
        admin,
        Method::PUT,
        &format!("/api/nodes/{node}/access"),
        Some(json!({ "email": user.email, "role": role })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

fn text_kind() -> Value {
    json!({ "kind": "text", "multiline": false, "max_length": 255 })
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

async fn new_column(
    server: &Site,
    user: &TestUser,
    level_site: Option<&str>,
    id: Uuid,
    name: &str,
) {
    let path = level_site.map_or_else(
        || "/api/columns".to_owned(),
        |site| format!("/api/columns?site={site}"),
    );
    let (status, body) = call(
        server,
        user,
        Method::POST,
        &path,
        Some(json!({
            "id": id,
            "name": name,
            "description": "",
            "group": "General",
            "kind": text_kind(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn new_type(server: &Site, user: &TestUser, level_site: Option<&str>, body: Value) {
    let path = level_site.map_or_else(
        || "/api/types".to_owned(),
        |site| format!("/api/types?site={site}"),
    );
    let (status, body) = call(server, user, Method::POST, &path, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn new_list(
    server: &Site,
    user: &TestUser,
    site: &str,
    name: &str,
    content_type: Uuid,
) -> (StatusCode, Value) {
    call(
        server,
        user,
        Method::POST,
        &format!("/api/sites/{site}/lists"),
        Some(json!({
            "name": name,
            "type": content_type,
            "description": format!("{name} records"),
        })),
    )
    .await
}

async fn one_field_type(server: &Site, root: &TestUser, name: &str) -> (Uuid, Uuid) {
    let column = Uuid::new_v4();
    new_column(server, root, None, column, "Title").await;
    let content_type = Uuid::new_v4();
    new_type(
        server,
        root,
        None,
        json!({
            "id": content_type,
            "name": name,
            "description": "",
            "parent": null,
            "fields": [field(column)],
            "groups": [],
            "changes": [],
        }),
    )
    .await;
    (content_type, column)
}

fn list_id(body: &Value) -> Uuid {
    Uuid::parse_str(body["id"].as_str().unwrap()).unwrap()
}

async fn physical_table(server: &Site, list: Uuid) -> String {
    let table_no: i32 = sqlx::query_scalar("select table_no from lists where id = $1")
        .bind(list)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    format!("lt_{table_no}")
}

#[tokio::test]
async fn site_manager_creates_lists_on_two_sites() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let manager = server.user("Maya").await;
    let site_a = create_site(&server, &root, "Site A").await;
    let site_b = create_site(&server, &root, "Site B").await;
    grant(&server, &root, &site_a, &manager, "owner").await;
    grant(&server, &root, &site_b, &manager, "owner").await;

    let inventory_type = one_field_type(&server, &root, "Inventory item").await.0;
    let purchase_type = one_field_type(&server, &root, "Purchase order").await.0;
    let cost_centre = Uuid::new_v4();
    new_column(&server, &manager, Some(&site_b), cost_centre, "Cost centre").await;
    let site_b_type = Uuid::new_v4();
    new_type(
        &server,
        &manager,
        Some(&site_b),
        json!({
            "id": site_b_type,
            "name": "Purchase order (B)",
            "description": "",
            "parent": purchase_type,
            "fields": [],
            "groups": [],
            "changes": [{
                "change": "add_field",
                "under": null,
                "field": field(cost_centre),
            }],
        }),
    )
    .await;

    let (status, inventory) = new_list(
        &server,
        &manager,
        &site_a,
        "Inventory items",
        inventory_type,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{inventory}");
    let (status, purchase_a) =
        new_list(&server, &manager, &site_a, "Purchase orders", purchase_type).await;
    assert_eq!(status, StatusCode::CREATED, "{purchase_a}");
    let (status, purchase_b) =
        new_list(&server, &manager, &site_b, "Purchase orders", site_b_type).await;
    assert_eq!(status, StatusCode::CREATED, "{purchase_b}");
    assert_eq!(purchase_b["type"]["name"], "Purchase order (B)");
    assert_eq!(purchase_b["type"]["version"], 1);
    assert_eq!(purchase_b["can"]["manage"], true);

    let (status, lists_a) = call(
        &server,
        &manager,
        Method::GET,
        &format!("/api/sites/{site_a}/lists"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{lists_a}");
    assert_eq!(lists_a.as_array().unwrap().len(), 2);
    let (status, lists_b) = call(
        &server,
        &manager,
        Method::GET,
        &format!("/api/sites/{site_b}/lists"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{lists_b}");
    assert_eq!(lists_b.as_array().unwrap().len(), 1);

    let site_a_column = Uuid::new_v4();
    new_column(
        &server,
        &manager,
        Some(&site_a),
        site_a_column,
        "Site A note",
    )
    .await;
    let site_a_only = Uuid::new_v4();
    new_type(
        &server,
        &manager,
        Some(&site_a),
        json!({
            "id": site_a_only,
            "name": "Site A only",
            "description": "",
            "parent": purchase_type,
            "fields": [],
            "groups": [],
            "changes": [{
                "change": "add_field",
                "under": null,
                "field": field(site_a_column),
            }],
        }),
    )
    .await;
    let (status, body) = new_list(&server, &manager, &site_b, "Wrong type", site_a_only).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_structure");
}

#[tokio::test]
async fn member_cannot_create_list() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let member = server.user("Mina").await;
    let site = create_site(&server, &root, "Team").await;
    grant(&server, &root, &site, &member, "editor").await;
    let content_type = one_field_type(&server, &root, "Task").await.0;

    let (status, body) = new_list(&server, &member, &site, "Tasks", content_type).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
}

#[tokio::test]
async fn list_record_is_on_its_own_ref_and_node_on_main() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let content_type = one_field_type(&server, &root, "Task").await.0;
    let (status, body) = new_list(&server, &root, &site, "Tasks", content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = list_id(&body);

    let store = server.store();
    let tree_record = store.read_tree_record(list).unwrap().unwrap();
    let list_record = store.read_list_record(list).unwrap().unwrap();

    assert_eq!(tree_record.kind, "list");
    assert_eq!(tree_record.parent, Some(Uuid::parse_str(&site).unwrap()));
    assert_eq!(tree_record.name, "Tasks");
    assert!(store.list_tip(list).unwrap().is_some());
    assert_eq!(list_record.id, list);
    assert_eq!(list_record.site.to_string(), site);
    assert_eq!(list_record.content_type, content_type);
    assert_eq!(list_record.database, "main");
    assert_eq!(list_record.description, "Tasks records");
}

#[tokio::test]
async fn list_tables_exist_after_create() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let (content_type, column) = one_field_type(&server, &root, "Task").await;
    let (status, body) = new_list(&server, &root, &site, "Tasks", content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = list_id(&body);
    let table = physical_table(&server, list).await;

    let columns: Vec<String> = sqlx::query_scalar(
        "select column_name from information_schema.columns \
         where table_schema = current_schema() and table_name = $1 order by ordinal_position",
    )
    .bind(&table)
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap();
    let physical: String = sqlx::query_scalar(
        "select physical from list_column_map where list_id = $1 and column_id = $2",
    )
    .bind(list)
    .bind(column)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();

    assert!(columns.iter().any(|name| name == "id"));
    assert!(columns.iter().any(|name| name == "version"));
    assert!(columns.iter().any(|name| name == &physical));
}

#[tokio::test]
async fn org_type_change_reaches_both_lists() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site_a = create_site(&server, &root, "Site A").await;
    let site_b = create_site(&server, &root, "Site B").await;
    let (content_type, first_column) = one_field_type(&server, &root, "Purchase order").await;
    let (first_status, first) = new_list(&server, &root, &site_a, "Orders A", content_type).await;
    assert_eq!(first_status, StatusCode::CREATED, "{first}");
    let (second_status, second) = new_list(&server, &root, &site_b, "Orders B", content_type).await;
    assert_eq!(second_status, StatusCode::CREATED, "{second}");
    let lists = [list_id(&first), list_id(&second)];
    let amount = Uuid::new_v4();
    new_column(&server, &root, None, amount, "Amount").await;

    let (status, changed) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{content_type}"),
        Some(json!({
            "version": 1,
            "fields": [field(first_column), field(amount)],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["version"], 2);

    for list in lists {
        let table = physical_table(&server, list).await;
        let physical: String = sqlx::query_scalar(
            "select physical from list_column_map where list_id = $1 and column_id = $2",
        )
        .bind(list)
        .bind(amount)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
        let exists: bool = sqlx::query_scalar(
            "select exists (select 1 from information_schema.columns \
             where table_schema = current_schema() and table_name = $1 and column_name = $2)",
        )
        .bind(table)
        .bind(physical)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
        assert!(exists, "the changed org type did not reach list {list}");
    }
}

#[tokio::test]
async fn hostile_names_are_only_data() {
    let _shared = DATABASE_WIDE.read().await;
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let prefix = "'); drop table nodes; -- 🧪";
    let hostile = format!("{prefix}{}", "x".repeat(120 - prefix.chars().count()));
    let choice = Uuid::new_v4();
    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": choice,
            "name": hostile,
            "description": "",
            "group": hostile,
            "kind": {
                "kind": "choice",
                "choices": [{
                    "value": "\"; drop table nodes; -- 🧪",
                    "colour": "odd'colour",
                }],
                "multiple": false,
            },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let content_type = Uuid::new_v4();
    let group = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        json!({
            "id": content_type,
            "name": hostile,
            "description": "",
            "parent": null,
            "fields": [],
            "groups": [{
                "id": group,
                "name": hostile,
                "repeating": true,
                "fields": [field(choice)],
                "groups": [],
            }],
            "changes": [],
        }),
    )
    .await;

    let (status, created) = new_list(&server, &root, &site, &hostile, content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["name"], hostile);
    let (status, shown) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/lists/{}", created["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["name"], hostile);
    assert_eq!(shown["type"]["name"], hostile);
    assert_eq!(shown["resolved"]["root"]["groups"][0]["name"], hostile);
    assert_eq!(
        shown["resolved"]["root"]["groups"][0]["fields"][0]["column"]["name"],
        hostile
    );
    assert_eq!(
        shown["resolved"]["root"]["groups"][0]["fields"][0]["column"]["kind"]["choices"][0]["value"],
        "\"; drop table nodes; -- 🧪"
    );
    let nodes_exist: bool = sqlx::query_scalar("select to_regclass('nodes') is not null")
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    assert!(nodes_exist);
}

#[tokio::test]
async fn deleted_list_goes_to_site_bin_and_purge_drops_tables() {
    let _shared = DATABASE_WIDE.read().await;
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let column = Uuid::new_v4();
    new_column(&server, &root, None, column, "Step").await;
    let content_type = Uuid::new_v4();
    let group = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        json!({
            "id": content_type,
            "name": "Task",
            "description": "",
            "parent": null,
            "fields": [],
            "groups": [{
                "id": group,
                "name": "Steps",
                "repeating": true,
                "fields": [field(column)],
                "groups": [],
            }],
            "changes": [],
        }),
    )
    .await;
    let (status, body) = new_list(&server, &root, &site, "Tasks", content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = list_id(&body);
    let table = physical_table(&server, list).await;
    let group_table: String = sqlx::query_scalar(
        "select physical from list_group_map where list_id = $1 and group_id = $2",
    )
    .bind(list)
    .bind(group)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();

    let (status, body) = call(
        &server,
        &root,
        Method::DELETE,
        &format!("/api/nodes/{list}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/lists/{list}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, restored) = call(
        &server,
        &root,
        Method::POST,
        &format!("/api/bin/{list}/restore"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    let (status, shown) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/lists/{list}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let (status, body) = call(
        &server,
        &root,
        Method::DELETE,
        &format!("/api/nodes/{list}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, bin) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/sites/{site}/bin"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bin}");
    assert!(bin.to_string().contains(&list.to_string()));

    for expected in [StatusCode::NO_CONTENT, StatusCode::NO_CONTENT] {
        let (status, body) = call(
            &server,
            &root,
            Method::DELETE,
            &format!("/api/bin/{list}"),
            None,
        )
        .await;
        assert_eq!(status, expected, "{body}");
    }

    let table_exists: bool = sqlx::query_scalar("select to_regclass($1) is not null")
        .bind(&table)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    let group_table_exists: bool = sqlx::query_scalar("select to_regclass($1) is not null")
        .bind(&group_table)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    let list_exists: bool = sqlx::query_scalar("select exists (select 1 from lists where id = $1)")
        .bind(list)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    let maps_exist: bool = sqlx::query_scalar(
        "select exists (select 1 from list_column_map where list_id = $1) or \
                exists (select 1 from list_group_map where list_id = $1)",
    )
    .bind(list)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    assert!(!table_exists);
    assert!(!group_table_exists);
    assert!(!list_exists);
    assert!(!maps_exist);
}

/// A concurrent index build waits for every older snapshot in the database. A new list's tables
/// are empty, so its indexes are built plainly and its creation does not wait on an open
/// snapshot. An index added later to its existing table is built concurrently: it waits past its
/// two-second lock timeout here, the list keeps its tables and mapping rows, only the index
/// stays pending, and the pending sweep finishes it.
#[tokio::test]
async fn created_list_has_tables_and_maps_while_its_indexes_wait() {
    let _alone = DATABASE_WIDE.write().await;
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let title = Uuid::new_v4();
    new_column(&server, &root, None, title, "Title").await;
    let step = Uuid::new_v4();
    new_column(&server, &root, None, step, "Step").await;
    let code = Uuid::new_v4();
    new_column(&server, &root, None, code, "Code").await;
    let content_type = Uuid::new_v4();
    let group = Uuid::new_v4();
    let mut indexed_title = field(title);
    indexed_title["indexed"] = json!(true);
    new_type(
        &server,
        &root,
        None,
        json!({
            "id": content_type,
            "name": "Task",
            "description": "",
            "parent": null,
            "fields": [indexed_title],
            "groups": [{
                "id": group,
                "name": "Steps",
                "repeating": true,
                "fields": [field(step)],
                "groups": [],
            }],
            "changes": [],
        }),
    )
    .await;
    let mut held = server.records_db().test_pool().acquire().await.unwrap();
    sqlx::query("begin isolation level repeatable read")
        .execute(&mut *held)
        .await
        .unwrap();
    sqlx::query("select 1").execute(&mut *held).await.unwrap();

    let (status, body) = new_list(&server, &root, &site, "Tasks", content_type).await;

    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = list_id(&body);
    let table = physical_table(&server, list).await;
    let mapped_columns: i64 =
        sqlx::query_scalar("select count(*) from list_column_map where list_id = $1")
            .bind(list)
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap();
    let group_table: String = sqlx::query_scalar(
        "select physical from list_group_map where list_id = $1 and group_id = $2",
    )
    .bind(list)
    .bind(group)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    let tables_exist: bool =
        sqlx::query_scalar("select to_regclass($1) is not null and to_regclass($2) is not null")
            .bind(&table)
            .bind(&group_table)
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap();
    assert_eq!(mapped_columns, 2);
    assert!(tables_exist);
    assert!(
        !structure_pending(&server, list).await,
        "a new list's indexes should not wait on the open snapshot"
    );
    assert_eq!(body["structure_pending"], false, "{body}");

    let mut indexed_code = field(code);
    indexed_code["indexed"] = json!(true);
    let (status, changed) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{content_type}"),
        Some(json!({
            "version": 1,
            "fields": [indexed_title, indexed_code],
            "groups": [{
                "id": group,
                "name": "Steps",
                "repeating": true,
                "fields": [field(step)],
                "groups": [],
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let code_mapped: bool = sqlx::query_scalar(
        "select exists (select 1 from list_column_map where list_id = $1 and column_id = $2)",
    )
    .bind(list)
    .bind(code)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    assert!(code_mapped, "the new field's column waits for no index");
    assert!(
        structure_pending(&server, list).await,
        "the index on the existing table should have waited on the open snapshot"
    );

    sqlx::query("rollback").execute(&mut *held).await.unwrap();
    drop(held);
    let state = server.app_state().await;
    let mut pending = true;
    for _ in 0..5 {
        server::sweep_once(&state, time::OffsetDateTime::now_utc()).await;
        pending = sqlx::query_scalar("select structure_pending from lists where id = $1")
            .bind(list)
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap();
        if !pending {
            break;
        }
    }
    assert!(!pending, "the pending sweep did not finish the indexes");
    let indexes: Vec<String> = sqlx::query_scalar(
        "select indexname::text from pg_indexes \
         where schemaname = current_schema() and tablename = any($1) order by indexname",
    )
    .bind(vec![table.clone(), group_table.clone()])
    .fetch_all(server.records_db().test_pool())
    .await
    .unwrap();
    let title_index = format!("{table}_c_1_ix");
    assert!(indexes.contains(&title_index), "{indexes:?}");
    assert!(indexes.contains(&format!("{table}_c_3_ix")), "{indexes:?}");
    assert!(
        indexes.contains(&format!("{group_table}_item_ix")),
        "{indexes:?}"
    );
    assert!(
        indexes.contains(&format!("{group_table}_parent_ix")),
        "{indexes:?}"
    );
}

#[tokio::test]
async fn list_cannot_hold_folders_or_move() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let other = create_site(&server, &root, "Other").await;
    let content_type = one_field_type(&server, &root, "Task").await.0;
    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        &format!("/api/nodes/{site}/children"),
        Some(json!({ "kind": "list", "name": "Bypass" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "wrong_place");
    let (status, body) = new_list(&server, &root, &site, "Tasks", content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = body["id"].as_str().unwrap();

    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        &format!("/api/nodes/{list}/children"),
        Some(json!({ "kind": "folder", "name": "Inside" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "wrong_place");

    let (status, body) = call(
        &server,
        &root,
        Method::PATCH,
        &format!("/api/nodes/{list}"),
        Some(json!({ "parent": other })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "wrong_place");
}

async fn structure_pending(server: &Site, list: Uuid) -> bool {
    sqlx::query_scalar("select structure_pending from lists where id = $1")
        .bind(list)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap()
}

async fn relation_exists(server: &Site, name: &str) -> bool {
    sqlx::query_scalar("select to_regclass($1) is not null")
        .bind(name)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap()
}

async fn list_row_exists(server: &Site, list: Uuid) -> bool {
    sqlx::query_scalar("select exists (select 1 from lists where id = $1)")
        .bind(list)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap()
}

/// Runs the periodic sweep until the list's row is gone, at most five times.
async fn sweep_until_list_gone(server: &Site, list: Uuid) {
    let state = server.app_state().await;
    for _ in 0..5 {
        if !list_row_exists(server, list).await {
            return;
        }
        server::sweep_once(&state, time::OffsetDateTime::now_utc()).await;
    }
    assert!(
        !list_row_exists(server, list).await,
        "the sweep did not finish purging list {list}"
    );
}

/// A purge that waits for a table lock leaves the list pending; a type change landing then must
/// not give the purged list tables or clear its pending flag, and the sweep still purges it.
#[tokio::test]
async fn type_change_during_pending_purge_still_purges() {
    let _alone = DATABASE_WIDE.write().await;
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let (content_type, first_column) = one_field_type(&server, &root, "Task").await;
    let (status, body) = new_list(&server, &root, &site, "Tasks", content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = list_id(&body);
    let table = physical_table(&server, list).await;
    let (status, body) = call(
        &server,
        &root,
        Method::DELETE,
        &format!("/api/nodes/{list}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let mut held = server.records_db().test_pool().acquire().await.unwrap();
    sqlx::query("begin").execute(&mut *held).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "lock table {table} in access share mode"
    )))
    .execute(&mut *held)
    .await
    .unwrap();
    for _ in 0..2 {
        let (status, body) = call(
            &server,
            &root,
            Method::DELETE,
            &format!("/api/bin/{list}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    assert!(list_row_exists(&server, list).await);
    assert!(structure_pending(&server, list).await);

    let amount = Uuid::new_v4();
    new_column(&server, &root, None, amount, "Amount").await;
    let (status, changed) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{content_type}"),
        Some(json!({
            "version": 1,
            "fields": [field(first_column), field(amount)],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let amount_mapped: bool = sqlx::query_scalar(
        "select exists (select 1 from list_column_map where list_id = $1 and column_id = $2)",
    )
    .bind(list)
    .bind(amount)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    assert!(!amount_mapped, "a purged list was given a new column");
    assert!(structure_pending(&server, list).await);

    sqlx::query("rollback").execute(&mut *held).await.unwrap();
    drop(held);
    sweep_until_list_gone(&server, list).await;
    assert!(!relation_exists(&server, &table).await);
}

/// A create that committed answers 201 even when the list's tables cannot be made yet; the
/// answer and the list say the structure is pending.
#[tokio::test]
async fn create_answers_201_with_structure_pending_when_tables_wait() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let content_type = one_field_type(&server, &root, "Task").await.0;
    // A view already holding the next list's table name makes adding its columns fail.
    let next: i64 = sqlx::query_scalar(
        "select case when is_called then last_value + 1 else last_value end from list_table_no",
    )
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create view lt_{next} as select 1 as placeholder"
    )))
    .execute(server.records_db().test_pool())
    .await
    .unwrap();

    let (status, body) = new_list(&server, &root, &site, "Tasks", content_type).await;

    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["structure_pending"], true, "{body}");
    let list = list_id(&body);
    assert_eq!(physical_table(&server, list).await, format!("lt_{next}"));
    assert!(structure_pending(&server, list).await);
    let (status, shown) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/lists/{list}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["structure_pending"], true);
}

#[tokio::test]
async fn site_member_cannot_rename_or_delete_a_list() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let member = server.user("Mina").await;
    let site = create_site(&server, &root, "Team").await;
    grant(&server, &root, &site, &member, "editor").await;
    let content_type = one_field_type(&server, &root, "Task").await.0;
    let (status, body) = new_list(&server, &root, &site, "Tasks", content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = list_id(&body);

    let (rename_status, renamed) = call(
        &server,
        &member,
        Method::PATCH,
        &format!("/api/nodes/{list}"),
        Some(json!({ "name": "Renamed" })),
    )
    .await;
    let (delete_status, deleted) = call(
        &server,
        &member,
        Method::DELETE,
        &format!("/api/nodes/{list}"),
        None,
    )
    .await;

    assert_eq!(rename_status, StatusCode::FORBIDDEN, "{renamed}");
    assert_eq!(delete_status, StatusCode::FORBIDDEN, "{deleted}");
    let (status, shown) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/lists/{list}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["name"], "Tasks");
}

#[tokio::test]
async fn site_purge_drops_its_lists_tables() {
    let _shared = DATABASE_WIDE.read().await;
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let column = Uuid::new_v4();
    new_column(&server, &root, None, column, "Step").await;
    let content_type = Uuid::new_v4();
    let group = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        json!({
            "id": content_type,
            "name": "Task",
            "description": "",
            "parent": null,
            "fields": [],
            "groups": [{
                "id": group,
                "name": "Steps",
                "repeating": true,
                "fields": [field(column)],
                "groups": [],
            }],
            "changes": [],
        }),
    )
    .await;
    let (status, body) = new_list(&server, &root, &site, "Tasks", content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = list_id(&body);
    let table = physical_table(&server, list).await;
    let group_table: String = sqlx::query_scalar(
        "select physical from list_group_map where list_id = $1 and group_id = $2",
    )
    .bind(list)
    .bind(group)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();

    let (status, body) = call(
        &server,
        &root,
        Method::DELETE,
        &format!("/api/sites/{site}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &server,
        &root,
        Method::DELETE,
        &format!("/api/admin/sites/{site}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    sweep_until_list_gone(&server, list).await;

    assert!(!relation_exists(&server, &table).await);
    assert!(!relation_exists(&server, &group_table).await);
}

/// One list that cannot be described does not fail its site's listing.
#[tokio::test]
async fn broken_list_is_marked_unavailable_in_the_site_listing() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let content_type = one_field_type(&server, &root, "Task").await.0;
    let (status, good) = new_list(&server, &root, &site, "Good", content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{good}");
    let (status, broken) = new_list(&server, &root, &site, "Broken", content_type).await;
    assert_eq!(status, StatusCode::CREATED, "{broken}");
    // A content type known only to the database mirror cannot be resolved from Git.
    let mirror_only = Uuid::new_v4();
    sqlx::query(
        "insert into content_types \
             (id, level_site, name, description, version, record, created_at, created_by) \
         values ($1, null, 'Mirror only', '', 1, '{}'::jsonb, '', '{}'::jsonb)",
    )
    .bind(mirror_only)
    .execute(server.records_db().test_pool())
    .await
    .unwrap();
    sqlx::query("update lists set content_type = $2 where id = $1")
        .bind(list_id(&broken))
        .bind(mirror_only)
        .execute(server.records_db().test_pool())
        .await
        .unwrap();

    let (status, lists) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/sites/{site}/lists"),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{lists}");
    let lists = lists.as_array().unwrap();
    assert_eq!(lists.len(), 2);
    assert_eq!(lists[0]["name"], "Broken");
    assert_eq!(lists[0]["unavailable"], true);
    assert_eq!(lists[1]["name"], "Good");
    assert_eq!(lists[1]["structure_pending"], false);
}
