//! Reusable columns and content types over HTTP: organisation and site permissions, resolved
//! inheritance, optimistic type versions, the schema Git ref, and identifier-only events.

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

async fn create_site(site: &Site, admin: &TestUser, name: &str) -> String {
    let (status, body) = call(
        site,
        admin,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_owned()
}

async fn grant(site: &Site, admin: &TestUser, node: &str, user: &TestUser, role: &str) {
    let (status, body) = call(
        site,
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
    site: &Site,
    user: &TestUser,
    level_site: Option<&str>,
    id: Uuid,
    name: &str,
    kind: Value,
) -> Value {
    let path = level_site.map_or_else(
        || "/api/columns".to_owned(),
        |site| format!("/api/columns?site={site}"),
    );
    let (status, body) = call(
        site,
        user,
        Method::POST,
        &path,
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
    body
}

async fn new_type(site: &Site, user: &TestUser, level_site: Option<&str>, body: Value) -> Value {
    let path = level_site.map_or_else(
        || "/api/types".to_owned(),
        |site| format!("/api/types?site={site}"),
    );
    let (status, body) = call(site, user, Method::POST, &path, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

fn base_type(id: Uuid, name: &str, fields: Vec<Value>, groups: Vec<Value>) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": "",
        "parent": null,
        "fields": fields,
        "groups": groups,
        "changes": [],
    })
}

#[tokio::test]
async fn type_route_accepts_two_hundred_fields() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let mut fields = Vec::new();
    for number in 0..200 {
        let id = Uuid::new_v4();
        new_column(
            &server,
            &root,
            None,
            id,
            &format!("Field {number}"),
            text_kind(),
        )
        .await;
        fields.push(field(id));
    }
    let body = base_type(Uuid::new_v4(), "Wide type", fields, Vec::new());
    assert!(serde_json::to_vec(&body).unwrap().len() > 16 * 1024);

    let (status, answer) = call(&server, &root, Method::POST, "/api/types", Some(body)).await;

    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["fields"].as_array().unwrap().len(), 200);
}

async fn events(server: &Site, kind: &str) -> Vec<Value> {
    sqlx::query_scalar("select detail from events where kind = $1 order by id")
        .bind(kind)
        .fetch_all(server.records_db().test_pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn admin_makes_org_columns_and_purchase_order() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let supplier = Uuid::new_v4();
    let status = Uuid::new_v4();
    let order_date = Uuid::new_v4();
    let amount = Uuid::new_v4();
    let product = Uuid::new_v4();
    let quantity = Uuid::new_v4();
    let unit_price = Uuid::new_v4();
    let serial = Uuid::new_v4();
    for (id, name, kind) in [
        (supplier, "Supplier", text_kind()),
        (
            status,
            "Status",
            json!({
                "kind": "choice",
                "choices": [
                    { "value": "Draft", "colour": "grey" },
                    { "value": "Ordered", "colour": "blue" }
                ],
                "multiple": false,
            }),
        ),
        (
            order_date,
            "Order date",
            json!({ "kind": "date", "time": false }),
        ),
        (
            amount,
            "Amount",
            json!({ "kind": "currency", "code": "USD", "decimals": 2 }),
        ),
        (
            product,
            "Product",
            json!({ "kind": "lookup", "list": Uuid::new_v4(), "shown": Uuid::new_v4() }),
        ),
        (
            quantity,
            "Quantity",
            json!({ "kind": "number", "decimals": 0, "min": "0", "max": null }),
        ),
        (
            unit_price,
            "Unit price",
            json!({ "kind": "currency", "code": "USD", "decimals": 2 }),
        ),
        (serial, "Serial", text_kind()),
    ] {
        new_column(&server, &root, None, id, name, kind).await;
    }

    let type_id = Uuid::new_v4();
    let lines = Uuid::new_v4();
    let serial_numbers = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        base_type(
            type_id,
            "Purchase order",
            vec![
                field(supplier),
                field(status),
                field(order_date),
                field(amount),
            ],
            vec![json!({
                "id": lines,
                "name": "Lines",
                "repeating": true,
                "fields": [field(product), field(quantity), field(unit_price)],
                "groups": [{
                    "id": serial_numbers,
                    "name": "Serial numbers",
                    "repeating": true,
                    "fields": [field(serial)],
                    "groups": [],
                }],
            })],
        ),
    )
    .await;

    let (status_code, shown) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/types/{type_id}"),
        None,
    )
    .await;
    assert_eq!(status_code, StatusCode::OK, "{shown}");
    assert_eq!(shown["record"]["name"], "Purchase order");
    assert_eq!(shown["resolved"]["root"]["groups"][0]["name"], "Lines");
    assert_eq!(
        shown["resolved"]["root"]["groups"][0]["groups"][0]["name"],
        "Serial numbers"
    );
    assert_eq!(
        shown["resolved"]["root"]["groups"][0]["groups"][0]["fields"][0]["column"]["id"],
        serial.to_string()
    );
}

#[tokio::test]
async fn site_manager_makes_site_type_derived_from_org() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let manager = server.user("Maya").await;
    let site = create_site(&server, &root, "Team").await;
    grant(&server, &root, &site, &manager, "owner").await;
    let supplier = Uuid::new_v4();
    new_column(&server, &root, None, supplier, "Supplier", text_kind()).await;
    let base = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        base_type(base, "Purchase order", vec![field(supplier)], Vec::new()),
    )
    .await;
    let cost_centre = Uuid::new_v4();
    new_column(
        &server,
        &manager,
        Some(&site),
        cost_centre,
        "Cost centre",
        text_kind(),
    )
    .await;
    let derived = Uuid::new_v4();
    new_type(
        &server,
        &manager,
        Some(&site),
        json!({
            "id": derived,
            "name": "Purchase order (Team)",
            "description": "",
            "parent": base,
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
    let (status, shown) = call(
        &server,
        &manager,
        Method::GET,
        &format!("/api/types/{derived}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let fields = shown["resolved"]["root"]["fields"].as_array().unwrap();
    assert!(
        fields
            .iter()
            .any(|field| field["column"]["id"] == supplier.to_string())
    );
    assert!(
        fields
            .iter()
            .any(|field| field["column"]["id"] == cost_centre.to_string())
    );
}

#[tokio::test]
async fn non_admin_cannot_change_org_definitions() {
    let server = spawn_server().await;
    let member = server.user("Mina").await;
    let column = Uuid::new_v4();
    let (status, body) = call(
        &server,
        &member,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": column,
            "name": "Supplier",
            "description": "",
            "group": "General",
            "kind": text_kind(),
        })),
    )
    .await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("forbidden"))
    );
    let (status, body) = call(
        &server,
        &member,
        Method::POST,
        "/api/types",
        Some(base_type(Uuid::new_v4(), "Order", Vec::new(), Vec::new())),
    )
    .await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("forbidden"))
    );
}

#[tokio::test]
async fn member_without_manage_site_cannot_make_site_columns() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let member = server.user("Mina").await;
    let site = create_site(&server, &root, "Team").await;
    grant(&server, &root, &site, &member, "editor").await;
    let (status, body) = call(
        &server,
        &member,
        Method::POST,
        &format!("/api/columns?site={site}"),
        Some(json!({
            "id": Uuid::new_v4(),
            "name": "Cost centre",
            "description": "",
            "group": "General",
            "kind": text_kind(),
        })),
    )
    .await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("forbidden"))
    );
}

#[tokio::test]
async fn site_type_cannot_derive_from_another_site() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let first_site = create_site(&server, &root, "First").await;
    let second_site = create_site(&server, &root, "Second").await;
    let parent = Uuid::new_v4();
    new_type(
        &server,
        &root,
        Some(&first_site),
        base_type(parent, "First type", Vec::new(), Vec::new()),
    )
    .await;
    let child = Uuid::new_v4();

    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        &format!("/api/types?site={second_site}"),
        Some(json!({
            "id": child,
            "name": "Invalid child",
            "description": "",
            "parent": parent,
            "fields": [],
            "groups": [],
            "changes": [{
                "change": "add_group",
                "under": null,
                "group": {
                    "id": Uuid::new_v4(),
                    "name": "Details",
                    "repeating": false,
                    "fields": [],
                    "groups": [],
                },
            }],
        })),
    )
    .await;

    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_structure"))
    );
    assert!(
        server
            .store()
            .read_schema()
            .unwrap()
            .1
            .iter()
            .all(|record| record.id != child)
    );
}

#[tokio::test]
async fn org_type_cannot_derive_from_a_site_type() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = create_site(&server, &root, "Team").await;
    let parent = Uuid::new_v4();
    new_type(
        &server,
        &root,
        Some(&site),
        base_type(parent, "Site type", Vec::new(), Vec::new()),
    )
    .await;
    let child = Uuid::new_v4();

    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": child,
            "name": "Invalid organisation child",
            "description": "",
            "parent": parent,
            "fields": [],
            "groups": [],
            "changes": [{
                "change": "add_group",
                "under": null,
                "group": {
                    "id": Uuid::new_v4(),
                    "name": "Details",
                    "repeating": false,
                    "fields": [],
                    "groups": [],
                },
            }],
        })),
    )
    .await;

    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_structure"))
    );
    assert!(
        server
            .store()
            .read_schema()
            .unwrap()
            .1
            .iter()
            .all(|record| record.id != child)
    );
}

#[tokio::test]
async fn invalid_column_record_is_422_before_git() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let id = Uuid::new_v4();
    new_column(&server, &root, None, id, "Summary", text_kind()).await;

    let (status, body) = call(
        &server,
        &root,
        Method::PATCH,
        &format!("/api/columns/{id}"),
        Some(json!({
            "kind": { "kind": "text", "multiline": false, "max_length": 5000 }
        })),
    )
    .await;

    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_structure"))
    );
    let (columns, _) = server.store().read_schema().unwrap();
    let stored = columns.iter().find(|record| record.id == id).unwrap();
    assert_eq!(
        stored.kind,
        revisions::ColumnKind::Text {
            multiline: false,
            max_length: 255,
        }
    );
}

#[tokio::test]
async fn choice_rules_are_checked() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    for choices in [
        json!([{ "value": "  ", "colour": null }]),
        json!([
            { "value": "Draft", "colour": null },
            { "value": " Draft ", "colour": null }
        ]),
        json!([{ "value": "Draft|Sent", "colour": null }]),
    ] {
        let id = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/columns",
            Some(json!({
                "id": id,
                "name": "Status",
                "description": "",
                "group": "General",
                "kind": { "kind": "choice", "choices": choices, "multiple": false }
            })),
        )
        .await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "invalid_structure");
        assert_eq!(body["column"], id.to_string());
        assert!(
            server
                .store()
                .read_schema()
                .unwrap()
                .0
                .iter()
                .all(|record| record.id != id)
        );
    }
}

#[tokio::test]
async fn min_above_max_is_refused() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let id = Uuid::new_v4();

    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": id,
            "name": "Quantity",
            "description": "",
            "group": "General",
            "kind": { "kind": "number", "decimals": 2, "min": "10", "max": "5" }
        })),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_structure");
    assert_eq!(body["column"], id.to_string());
    assert!(
        server
            .store()
            .read_schema()
            .unwrap()
            .0
            .iter()
            .all(|record| record.id != id)
    );
}

#[tokio::test]
async fn definition_names_and_decimal_limit_are_checked() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    for (name, kind) in [
        (
            "Bad\u{202e}name",
            json!({ "kind": "text", "multiline": false, "max_length": 255 }),
        ),
        (
            "Too precise",
            json!({ "kind": "number", "decimals": 11, "min": null, "max": null }),
        ),
    ] {
        let id = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/columns",
            Some(json!({
                "id": id,
                "name": name,
                "description": "",
                "group": "General",
                "kind": kind
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "invalid_structure");
        assert_eq!(body["column"], id.to_string());
    }

    let group_id = Uuid::new_v4();
    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        "/api/types",
        Some(base_type(
            Uuid::new_v4(),
            "Order",
            Vec::new(),
            vec![json!({
                "id": group_id,
                "name": "Bad\u{202e}group",
                "repeating": false,
                "fields": [],
                "groups": []
            })],
        )),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_structure");
    assert_eq!(body["column"], group_id.to_string());
}

#[tokio::test]
async fn repeating_group_change_is_refused_for_now() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let type_id = Uuid::new_v4();
    let group_id = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        base_type(
            type_id,
            "Order",
            Vec::new(),
            vec![json!({
                "id": group_id,
                "name": "Details",
                "repeating": false,
                "fields": [],
                "groups": [],
            })],
        ),
    )
    .await;

    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{type_id}"),
        Some(json!({
            "version": 1,
            "groups": [{
                "id": group_id,
                "name": "Details",
                "repeating": true,
                "fields": [],
                "groups": [],
            }],
        })),
    )
    .await;

    assert_eq!(
        (status, body["error"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("kind_change_not_yet")
        )
    );
    let (_, types) = server.store().read_schema().unwrap();
    let stored = types.iter().find(|record| record.id == type_id).unwrap();
    assert_eq!(stored.version, 1);
    assert!(!stored.groups[0].repeating);
}

#[tokio::test]
async fn stale_type_version_is_409() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let id = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        base_type(id, "Order", Vec::new(), Vec::new()),
    )
    .await;
    let (status, changed) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{id}"),
        Some(json!({ "version": 1, "name": "Order record" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["version"], 2);
    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{id}"),
        Some(json!({ "version": 1, "description": "Late edit" })),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("type_changed"))
    );
}

#[tokio::test]
async fn kind_change_is_refused_for_now() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let id = Uuid::new_v4();
    new_column(&server, &root, None, id, "Status", text_kind()).await;
    let (status, body) = call(
        &server,
        &root,
        Method::PATCH,
        &format!("/api/columns/{id}"),
        Some(json!({
            "kind": {
                "kind": "choice",
                "choices": [{ "value": "Draft", "colour": null }],
                "multiple": false,
            }
        })),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("kind_change_not_yet")
        )
    );
}

#[tokio::test]
async fn definitions_are_in_git_on_schema_ref() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let column = Uuid::new_v4();
    let content_type = Uuid::new_v4();
    new_column(&server, &root, None, column, "Supplier", text_kind()).await;
    new_type(
        &server,
        &root,
        None,
        base_type(content_type, "Order", vec![field(column)], Vec::new()),
    )
    .await;
    let (columns, types) = server.store().read_schema().unwrap();
    assert!(columns.iter().any(|record| record.id == column));
    assert!(types.iter().any(|record| record.id == content_type));
    assert!(server.store().schema_tip().unwrap().is_some());
}

#[tokio::test]
async fn events_name_ids_only() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let column = Uuid::new_v4();
    let content_type = Uuid::new_v4();
    new_column(&server, &root, None, column, "Supplier", text_kind()).await;
    let (status, body) = call(
        &server,
        &root,
        Method::PATCH,
        &format!("/api/columns/{column}"),
        Some(json!({ "name": "Vendor" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    new_type(
        &server,
        &root,
        None,
        base_type(content_type, "Order", vec![field(column)], Vec::new()),
    )
    .await;
    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{content_type}"),
        Some(json!({ "version": 1, "name": "Purchase order" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert_eq!(
        events(&server, "column.created").await,
        vec![json!({ "id": column })]
    );
    assert_eq!(
        events(&server, "column.changed").await,
        vec![json!({ "id": column })]
    );
    assert_eq!(
        events(&server, "content_type.created").await,
        vec![json!({ "id": content_type, "version": 1 })]
    );
    assert_eq!(
        events(&server, "content_type.changed").await,
        vec![json!({ "id": content_type, "version": 2 })]
    );
}

fn stored_type(server: &common::TestServer, id: Uuid) -> revisions::TypeRecord {
    server
        .store()
        .read_schema()
        .unwrap()
        .1
        .into_iter()
        .find(|record| record.id == id)
        .unwrap()
}

fn hidden_field(column: Uuid) -> Value {
    let mut use_ = field(column);
    use_["hidden"] = json!(true);
    use_
}

fn derived(id: Uuid, name: &str, parent: Uuid, changes: Vec<Value>) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": "",
        "parent": parent,
        "fields": [],
        "groups": [],
        "changes": changes,
    })
}

#[tokio::test]
async fn change_use_of_absent_column_is_refused() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let title = Uuid::new_v4();
    let absent = Uuid::new_v4();
    new_column(&server, &root, None, title, "Title", text_kind()).await;
    new_column(&server, &root, None, absent, "Absent", text_kind()).await;
    let parent = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        base_type(parent, "Order", vec![field(title)], Vec::new()),
    )
    .await;
    let child = Uuid::new_v4();
    let change_absent = json!({
        "change": "change_use",
        "column": absent,
        "field": hidden_field(absent),
    });

    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        "/api/types",
        Some(derived(
            child,
            "Order (child)",
            parent,
            vec![change_absent.clone()],
        )),
    )
    .await;

    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_structure")),
        "{body}"
    );
    assert!(
        server
            .store()
            .read_schema()
            .unwrap()
            .1
            .iter()
            .all(|record| record.id != child)
    );

    new_type(
        &server,
        &root,
        None,
        derived(child, "Order (child)", parent, Vec::new()),
    )
    .await;
    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{child}"),
        Some(json!({ "version": 1, "changes": [change_absent] })),
    )
    .await;

    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_structure")),
        "{body}"
    );
    let stored = stored_type(&server, child);
    assert_eq!(stored.version, 1);
    assert!(stored.changes.is_empty());
}

#[tokio::test]
async fn parent_may_drop_a_field_a_child_customises() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let title = Uuid::new_v4();
    let notes = Uuid::new_v4();
    new_column(&server, &root, None, title, "Title", text_kind()).await;
    new_column(&server, &root, None, notes, "Notes", text_kind()).await;
    let parent = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        base_type(
            parent,
            "Order",
            vec![field(title), field(notes)],
            Vec::new(),
        ),
    )
    .await;
    let child = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        derived(
            child,
            "Order (child)",
            parent,
            vec![json!({
                "change": "change_use",
                "column": notes,
                "field": hidden_field(notes),
            })],
        ),
    )
    .await;

    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{parent}"),
        Some(json!({ "version": 1, "fields": [field(title)] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, shown) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/types/{child}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let fields = shown["resolved"]["root"]["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 1, "{shown}");
    assert_eq!(fields[0]["column"]["id"], title.to_string());
}

#[tokio::test]
async fn remove_then_add_is_one_change() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let title = Uuid::new_v4();
    new_column(&server, &root, None, title, "Title", text_kind()).await;
    let parent = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        base_type(parent, "Order", vec![field(title)], Vec::new()),
    )
    .await;
    let child = Uuid::new_v4();

    new_type(
        &server,
        &root,
        None,
        derived(
            child,
            "Order (child)",
            parent,
            vec![
                json!({ "change": "remove", "id": title }),
                json!({ "change": "add_field", "under": null, "field": hidden_field(title) }),
            ],
        ),
    )
    .await;

    let stored = stored_type(&server, child);
    let hidden: revisions::FieldUse = serde_json::from_value(hidden_field(title)).unwrap();
    assert_eq!(
        stored.changes,
        vec![revisions::TypeChange::ChangeUse {
            column: title,
            field: hidden,
        }]
    );

    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{child}"),
        Some(json!({
            "version": 1,
            "changes": [
                { "change": "remove", "id": title },
                { "change": "add_field", "under": null, "field": field(title) },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let stored = stored_type(&server, child);
    assert_eq!(stored.version, 2);
    assert!(stored.changes.is_empty(), "{:?}", stored.changes);
    let (status, shown) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/types/{child}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        shown["resolved"]["root"]["fields"][0]["uses"]["hidden"],
        false
    );
}

#[tokio::test]
async fn remove_then_add_under_another_group_is_kept_as_a_move() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let title = Uuid::new_v4();
    new_column(&server, &root, None, title, "Title", text_kind()).await;
    let parent = Uuid::new_v4();
    let details = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        base_type(
            parent,
            "Order",
            vec![field(title)],
            vec![json!({
                "id": details,
                "name": "Details",
                "repeating": false,
                "fields": [],
                "groups": [],
            })],
        ),
    )
    .await;
    let child = Uuid::new_v4();

    new_type(
        &server,
        &root,
        None,
        derived(
            child,
            "Order (child)",
            parent,
            vec![
                json!({ "change": "remove", "id": title }),
                json!({ "change": "add_field", "under": details, "field": field(title) }),
            ],
        ),
    )
    .await;

    let stored = stored_type(&server, child);
    let title_use: revisions::FieldUse = serde_json::from_value(field(title)).unwrap();
    assert_eq!(
        stored.changes,
        vec![
            revisions::TypeChange::Remove { id: title },
            revisions::TypeChange::AddField {
                under: Some(details),
                field: title_use,
            },
        ]
    );
    let (status, shown) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/types/{child}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert!(
        shown["resolved"]["root"]["fields"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{shown}"
    );
    assert_eq!(
        shown["resolved"]["root"]["groups"][0]["fields"][0]["column"]["id"],
        title.to_string()
    );
}

#[tokio::test]
async fn stale_change_is_dropped_when_the_child_is_saved() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let title = Uuid::new_v4();
    let notes = Uuid::new_v4();
    new_column(&server, &root, None, title, "Title", text_kind()).await;
    new_column(&server, &root, None, notes, "Notes", text_kind()).await;
    let parent = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        base_type(
            parent,
            "Order",
            vec![field(title), field(notes)],
            Vec::new(),
        ),
    )
    .await;
    let child = Uuid::new_v4();
    new_type(
        &server,
        &root,
        None,
        derived(
            child,
            "Order (child)",
            parent,
            vec![
                json!({ "change": "change_use", "column": title, "field": hidden_field(title) }),
                json!({ "change": "change_use", "column": notes, "field": hidden_field(notes) }),
            ],
        ),
    )
    .await;
    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{parent}"),
        Some(json!({ "version": 1, "fields": [field(title)] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{child}"),
        Some(json!({ "version": 1, "name": "Order (renamed)" })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = stored_type(&server, child);
    let title_hidden: revisions::FieldUse = serde_json::from_value(hidden_field(title)).unwrap();
    assert_eq!(stored.name, "Order (renamed)");
    assert_eq!(stored.version, 2);
    assert_eq!(
        stored.changes,
        vec![revisions::TypeChange::ChangeUse {
            column: title,
            field: title_hidden,
        }]
    );

    // Sending the stale change again with altered settings is a new change, and is refused.
    let (status, body) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{child}"),
        Some(json!({
            "version": 2,
            "changes": [{ "change": "change_use", "column": notes, "field": field(notes) }],
        })),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_structure")),
        "{body}"
    );
}
