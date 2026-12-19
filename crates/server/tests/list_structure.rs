//! The check before saving a list's structure change, and the usage of a type.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{Site, TestUser, spawn_server, spawn_server_config_without_workers};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::lists::migrate::advance;
use server::lists::structure_edit::{CheckInput, ListEdit, check_limited};
use uuid::Uuid;

const ONLY_ADMIN: &str = "Only an administrator can change organisation types.";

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
    let response = request.send().await.unwrap();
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

fn currency_kind() -> Value {
    json!({ "kind": "currency", "code": "EUR", "decimals": 2 })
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

fn rule_use(column: Uuid, required: bool, unique: bool) -> Value {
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

async fn new_column(
    server: &Site,
    user: &TestUser,
    level_site: Option<&str>,
    id: Uuid,
    name: &str,
    kind: Value,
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
            "kind": kind,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn make_site(server: &Site, root: &TestUser, name: &str) -> String {
    let (status, site) = call(
        server,
        root,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    site["id"].as_str().unwrap().to_owned()
}

async fn grant(server: &Site, root: &TestUser, node: &str, user: &TestUser, role: &str) {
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

async fn make_type(
    server: &Site,
    root: &TestUser,
    level_site: Option<&str>,
    name: &str,
    parent: Option<Uuid>,
    columns: &[Uuid],
) -> Uuid {
    let id = Uuid::new_v4();
    let path = level_site.map_or_else(
        || "/api/types".to_owned(),
        |site| format!("/api/types?site={site}"),
    );
    let (status, body) = call(
        server,
        root,
        Method::POST,
        &path,
        Some(json!({
            "id": id,
            "name": name,
            "description": "",
            "parent": parent,
            "fields": columns.iter().map(|column| field(*column)).collect::<Vec<_>>(),
            "groups": [],
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    id
}

async fn make_list(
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

/// Saves an item with these values (column and JSON value); returns its id and version.
async fn add_item(
    server: &Site,
    root: &TestUser,
    list: Uuid,
    values: &[(Uuid, Value)],
) -> (Uuid, String) {
    let values: serde_json::Map<String, Value> = values
        .iter()
        .map(|(column, value)| (column.to_string(), value.clone()))
        .collect();
    let (status, saved) = call(
        server,
        root,
        Method::POST,
        &format!("/api/lists/{list}/items"),
        Some(json!({ "values": values, "groups": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    (
        Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap(),
        saved["version"].as_str().unwrap().to_owned(),
    )
}

async fn check(
    server: &Site,
    user: &TestUser,
    list: Uuid,
    type_version: u32,
    edits: Value,
) -> (StatusCode, Value) {
    call(
        server,
        user,
        Method::POST,
        &format!("/api/lists/{list}/structure/check"),
        Some(json!({ "type_version": type_version, "edits": edits })),
    )
    .await
}

fn change_kind(column: Uuid, kind: &Value) -> Value {
    json!({ "edit": "change_kind", "column": column, "kind": kind })
}

/// An invoice list: a "Name" and an "Amount" text column; amounts are given with the items.
struct Invoices {
    root: TestUser,
    site: String,
    content_type: Uuid,
    name: Uuid,
    amount: Uuid,
    list: Uuid,
}

async fn invoices(server: &Site) -> Invoices {
    let root = server.admin("Root").await;
    let site = make_site(server, &root, "Finance").await;
    let (name, amount) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(server, &root, None, name, "Name", text_kind()).await;
    new_column(server, &root, None, amount, "Amount", text_kind()).await;
    let content_type = make_type(server, &root, None, "Invoice", None, &[name, amount]).await;
    let list = make_list(server, &root, &site, "Invoices", content_type).await;
    Invoices {
        root,
        site,
        content_type,
        name,
        amount,
        list,
    }
}

async fn add_invoice(server: &Site, w: &Invoices, list: Uuid, title: &str, amount: &str) -> Uuid {
    add_item(
        server,
        &w.root,
        list,
        &[(w.name, json!(title)), (w.amount, json!(amount))],
    )
    .await
    .0
}

#[tokio::test]
async fn check_counts_unconvertible_values() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    let mut bad = Vec::new();
    for index in 0..30 {
        let amount = if index % 10 == 5 { "n/a" } else { "12.5" };
        let item = add_invoice(&server, &w, w.list, &format!("Invoice {index}"), amount).await;
        if amount == "n/a" {
            bad.push(item);
        }
    }

    let (status, body) = check(
        &server,
        &w.root,
        w.list,
        1,
        json!([change_kind(w.amount, &currency_kind())]),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let conversion = &body["conversions"][0];
    assert_eq!(conversion["column"], json!(w.amount), "{body}");
    assert_eq!(conversion["name"], "Amount");
    assert_eq!(conversion["from"], "text");
    assert_eq!(conversion["to"], "currency");
    assert_eq!(conversion["unconvertible"], 3, "{body}");
    assert_eq!(conversion["counted"], true);
    let sample = conversion["sample"].as_array().unwrap();
    assert_eq!(sample.len(), 3, "{body}");
    for hit in sample {
        let item = Uuid::parse_str(hit["item"].as_str().unwrap()).unwrap();
        assert!(bad.contains(&item), "{hit}");
        assert_eq!(hit["value"], "n/a");
        assert_eq!(hit["list"], json!(w.list));
        // The title is the list's first text column.
        assert!(
            hit["title"].as_str().unwrap().starts_with("Invoice "),
            "{hit}"
        );
    }
    assert_eq!(body["rules"], json!([]));
    assert_eq!(body["no_conversion"], json!([]));
    assert_eq!(body["type"]["id"], json!(w.content_type));
    assert_eq!(body["type"]["name"], "Invoice");
    assert_eq!(body["type"]["level"], "org");
    assert_eq!(body["type"]["lists"], 1);
    assert_eq!(body["type"]["items"], 30);
    assert_eq!(body["type"]["can_update"], true);
    assert_eq!(body["type"]["reason"], Value::Null);
}

#[tokio::test]
async fn check_counts_across_all_lists_of_the_type() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    let derived = make_type(
        &server,
        &w.root,
        None,
        "Rush invoice",
        Some(w.content_type),
        &[],
    )
    .await;
    let other_site = make_site(&server, &w.root, "Hidden").await;
    let beta = make_list(&server, &w.root, &w.site, "Beta", w.content_type).await;
    let rush = make_list(&server, &w.root, &w.site, "Rush", derived).await;
    let hidden = make_list(
        &server,
        &w.root,
        &other_site,
        "Hidden invoices",
        w.content_type,
    )
    .await;
    for (list, bad) in [(w.list, 1), (beta, 2), (rush, 4), (hidden, 8)] {
        for index in 0..10 {
            let amount = if index < bad { "n/a" } else { "7" };
            add_invoice(&server, &w, list, &format!("Item {index}"), amount).await;
        }
    }
    // Someone who manages one site only, and sees nothing of the other.
    let manager = server.user("Manny").await;
    grant(&server, &w.root, &w.site, &manager, "owner").await;
    let edits = json!([change_kind(w.amount, &currency_kind())]);

    let (status, body) = check(&server, &manager, w.list, 1, edits.clone()).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    // The counts cover the type's lists and the derived type's, those the caller cannot see too.
    assert_eq!(body["type"]["lists"], 4, "{body}");
    assert_eq!(body["type"]["items"], 40, "{body}");
    let conversion = &body["conversions"][0];
    assert_eq!(conversion["unconvertible"], 1 + 2 + 4 + 8, "{body}");
    assert_eq!(conversion["counted"], true);
    // The sample holds only items of lists the caller can see.
    let sample = conversion["sample"].as_array().unwrap();
    assert_eq!(sample.len(), 1 + 2 + 4, "{body}");
    assert!(
        sample.iter().all(|hit| hit["list"] != json!(hidden)),
        "{body}"
    );
    assert!(!body.to_string().contains("Hidden invoices"), "{body}");
    assert!(!body.to_string().contains(&hidden.to_string()), "{body}");

    // The administrator sees every list, so its sample reaches the hidden one too.
    let (status, all) = check(&server, &w.root, w.list, 1, edits).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(
        all["conversions"][0]["sample"].as_array().unwrap().len(),
        15
    );
    assert!(all.to_string().contains(&hidden.to_string()), "{all}");
}

#[tokio::test]
async fn check_greys_out_update_for_site_manager_on_org_type() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    let manager = server.user("Manny").await;
    grant(&server, &w.root, &w.site, &manager, "owner").await;

    let (status, body) = check(&server, &manager, w.list, 1, json!([])).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["type"]["can_update"], false, "{body}");
    assert_eq!(body["type"]["reason"], ONLY_ADMIN);

    // A site's own type: the site's manager may update it; another site's manager may not.
    let (site_name, site_amount) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(
        &server,
        &w.root,
        Some(&w.site),
        site_name,
        "Label",
        text_kind(),
    )
    .await;
    new_column(
        &server,
        &w.root,
        Some(&w.site),
        site_amount,
        "Cost",
        text_kind(),
    )
    .await;
    let site_type = make_type(
        &server,
        &w.root,
        Some(&w.site),
        "Site type",
        None,
        &[site_name, site_amount],
    )
    .await;
    let site_list = make_list(&server, &w.root, &w.site, "Costs", site_type).await;
    let (status, mine) = check(&server, &manager, site_list, 1, json!([])).await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(mine["type"]["can_update"], true, "{mine}");
    assert_eq!(mine["type"]["reason"], Value::Null);
    assert_eq!(mine["type"]["level"], json!({ "site": w.site }), "{mine}");

    let admin_view = check(&server, &w.root, w.list, 1, json!([])).await.1;
    assert_eq!(admin_view["type"]["can_update"], true, "{admin_view}");
}

#[tokio::test]
async fn check_reports_no_conversion_for_lookup_target() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    add_invoice(&server, &w, w.list, "One", "1").await;
    let lookup = json!({ "kind": "lookup", "list": w.list, "shown": w.name });

    let (status, body) = check(
        &server,
        &w.root,
        w.list,
        1,
        json!([
            change_kind(w.amount, &lookup),
            change_kind(w.name, &currency_kind()),
        ]),
    )
    .await;

    // The check answers; the save (and the type update) is what is refused.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["no_conversion"],
        json!([{ "column": w.amount, "name": "Amount" }]),
        "{body}"
    );
    assert_eq!(body["conversions"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["conversions"][0]["column"], json!(w.name));
}

#[tokio::test]
async fn check_needs_manage_site() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    let editor = server.user("Eddie").await;
    let viewer = server.user("Vera").await;
    let stranger = server.user("Sam").await;
    grant(&server, &w.root, &w.site, &editor, "editor").await;
    grant(&server, &w.root, &w.site, &viewer, "viewer").await;

    for (user, wanted) in [
        (&editor, StatusCode::FORBIDDEN),
        (&viewer, StatusCode::FORBIDDEN),
        (&stranger, StatusCode::NOT_FOUND),
    ] {
        let (status, body) = check(&server, user, w.list, 1, json!([])).await;
        assert_eq!(status, wanted, "{body}");
    }
}

#[tokio::test]
async fn check_counts_rule_breaks() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    // Names: 8 items, 3 of them empty; amounts "a", "a", "a", "b", "b", "c", and two empty.
    let names = ["x", "", "y", "", "z", "", "w", "v"];
    let amounts = ["a", "a", "a", "b", "b", "c", "", ""];
    let mut items = Vec::new();
    for (name, amount) in names.iter().zip(amounts) {
        let mut values = Vec::new();
        if !name.is_empty() {
            values.push((w.name, json!(name)));
        }
        if !amount.is_empty() {
            values.push((w.amount, json!(amount)));
        }
        items.push(add_item(&server, &w.root, w.list, &values).await.0);
    }
    // One of the "a" items is in the bin: it neither breaks nor keeps a rule.
    let (_, version) = {
        let (status, current) = call(
            &server,
            &w.root,
            Method::GET,
            &format!("/api/lists/{}/items/{}", w.list, items[2]),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{current}");
        (items[2], current["version"].as_str().unwrap().to_owned())
    };
    let (status, binned) = call(
        &server,
        &w.root,
        Method::DELETE,
        &format!("/api/lists/{}/items/{}?version={version}", w.list, items[2]),
        None,
    )
    .await;
    assert!(status.is_success(), "{binned}");

    let (status, body) = check(
        &server,
        &w.root,
        w.list,
        1,
        json!([
            { "edit": "change_use", "column": w.name, "uses": rule_use(w.name, true, false) },
            { "edit": "change_use", "column": w.amount, "uses": rule_use(w.amount, false, true) },
        ]),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let rules = body["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 2, "{body}");
    assert_eq!(rules[0]["column"], json!(w.name));
    assert_eq!(rules[0]["name"], "Name");
    assert_eq!(rules[0]["rule"], "required");
    // The items 1, 3 and 5 have no name (item 2 is in the bin but has one).
    assert_eq!(rules[0]["breaking"], 3, "{body}");
    assert_eq!(rules[0]["counted"], true);
    assert_eq!(rules[0]["sample"].as_array().unwrap().len(), 3);
    assert_eq!(rules[1]["rule"], "unique");
    // "a" is held by two live items (one loses), "b" by two (one loses).
    assert_eq!(rules[1]["breaking"], 2, "{body}");
    assert_eq!(rules[1]["sample"].as_array().unwrap().len(), 2);
    assert_eq!(body["conversions"], json!([]));

    // A field added as required over items that have none breaks every live item.
    let added = Uuid::new_v4();
    new_column(&server, &w.root, None, added, "Approved by", text_kind()).await;
    let (status, body) = check(
        &server,
        &w.root,
        w.list,
        1,
        json!([{
            "edit": "add_field",
            "column": { "source": "existing", "id": added },
            "uses": rule_use(added, true, true),
        }]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rules = body["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 2, "{body}");
    assert_eq!(rules[0]["rule"], "required");
    assert_eq!(rules[0]["breaking"], 7, "{body}");
    assert_eq!(rules[0]["name"], "Approved by");
    // Nothing is shared when every value is empty.
    assert_eq!(rules[1]["rule"], "unique");
    assert_eq!(rules[1]["breaking"], 0, "{body}");

    // A rule that was on already is not counted again.
    let (status, body) = check(
        &server,
        &w.root,
        w.list,
        1,
        json!([{ "edit": "change_use", "column": w.name, "uses": rule_use(w.name, false, false) }]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rules"], json!([]));
}

#[tokio::test]
async fn usage_counts_lists_and_live_items() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    let derived = make_type(
        &server,
        &w.root,
        None,
        "Rush invoice",
        Some(w.content_type),
        &[],
    )
    .await;
    let second = make_list(&server, &w.root, &w.site, "Second", w.content_type).await;
    let rush = make_list(&server, &w.root, &w.site, "Rush", derived).await;
    let empty = make_list(&server, &w.root, &w.site, "Empty", w.content_type).await;
    for (list, count) in [(w.list, 5), (second, 3), (rush, 2)] {
        for index in 0..count {
            add_invoice(&server, &w, list, &format!("n{index}"), "1").await;
        }
    }
    let _ = empty;
    let (item, version) = add_item(&server, &w.root, second, &[(w.name, json!("gone"))]).await;
    let (status, binned) = call(
        &server,
        &w.root,
        Method::DELETE,
        &format!("/api/lists/{second}/items/{item}?version={version}"),
        None,
    )
    .await;
    assert!(status.is_success(), "{binned}");

    let (status, usage) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/types/{}/usage", w.content_type),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{usage}");
    // The type's own lists and the derived type's; the item in the bin is not counted.
    assert_eq!(usage, json!({ "lists": 4, "items": 10 }));
    let (_, derived_usage) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/types/{derived}/usage"),
        None,
    )
    .await;
    assert_eq!(derived_usage, json!({ "lists": 1, "items": 2 }));

    // A person who cannot see a site's type cannot ask about it.
    let stranger = server.user("Sam").await;
    let site_type = make_type(
        &server,
        &w.root,
        Some(&w.site),
        "Site type",
        None,
        &[w.name],
    )
    .await;
    let (status, _) = call(
        &server,
        &stranger,
        Method::GET,
        &format!("/api/types/{site_type}/usage"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn check_refuses_a_stale_type_version() {
    let server = spawn_server().await;
    let w = invoices(&server).await;

    let (status, body) = check(&server, &w.root, w.list, 7, json!([])).await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "type_changed");
}

#[tokio::test]
async fn check_refuses_edits_not_built_yet_and_unknown_ones() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    let group = Uuid::new_v4();

    for edit in [json!({ "edit": "move_field", "column": w.amount, "to": null })] {
        let (status, body) = check(&server, &w.root, w.list, 1, json!([edit])).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "kind_change_not_yet");
    }
    for edit in [
        // A group the type does not have.
        json!({ "edit": "set_repeating", "group": group, "repeating": true }),
        change_kind(Uuid::new_v4(), &currency_kind()),
        json!({ "edit": "remove", "id": Uuid::new_v4() }),
        json!({ "edit": "change_use", "column": Uuid::new_v4(), "uses": field(Uuid::new_v4()) }),
        json!({
            "edit": "add_field",
            "column": { "source": "existing", "id": w.amount },
            "uses": field(w.amount),
        }),
    ] {
        let (status, body) = check(&server, &w.root, w.list, 1, json!([edit])).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "invalid_request");
    }
}

#[tokio::test]
async fn check_stops_counting_at_the_limit() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    for index in 0..12 {
        add_invoice(&server, &w, w.list, &format!("n{index}"), "n/a").await;
    }
    let state = server.app_state().await;
    let actor = server.records_db().user(w.root.id).await.unwrap().unwrap();
    let input = || CheckInput {
        type_version: 1,
        edits: vec![
            serde_json::from_value::<ListEdit>(change_kind(w.amount, &currency_kind())).unwrap(),
        ],
    };

    let cut = check_limited(&state, &actor, w.list, input(), 5)
        .await
        .unwrap();
    let whole = check_limited(&state, &actor, w.list, input(), 12)
        .await
        .unwrap();
    let more = check_limited(&state, &actor, w.list, input(), 100)
        .await
        .unwrap();

    // Past the limit the answer carries what was counted and says it is not complete.
    assert_eq!(cut["conversions"][0]["counted"], false, "{cut}");
    assert_eq!(cut["conversions"][0]["unconvertible"], 5, "{cut}");
    // Exactly the limit is still complete.
    assert_eq!(whole["conversions"][0]["counted"], true, "{whole}");
    assert_eq!(whole["conversions"][0]["unconvertible"], 12);
    assert_eq!(more["conversions"][0]["unconvertible"], 12);
}

#[tokio::test]
async fn check_shares_one_budget_across_counts() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    for index in 0..12 {
        add_invoice(&server, &w, w.list, &format!("n{index}"), "n/a").await;
    }
    let state = server.app_state().await;
    let actor = server.records_db().user(w.root.id).await.unwrap().unwrap();
    let input = CheckInput {
        type_version: 1,
        edits: serde_json::from_value(json!([
            change_kind(w.amount, &currency_kind()),
            { "edit": "change_use", "column": w.name, "uses": rule_use(w.name, true, false) },
            { "edit": "change_use", "column": w.amount, "uses": rule_use(w.amount, false, true) },
        ]))
        .unwrap(),
    };

    // 12 rows for the first count leave 3 of 15 for the second, which has 12 to read.
    let answer = check_limited(&state, &actor, w.list, input, 15)
        .await
        .unwrap();

    assert_eq!(answer["conversions"][0]["counted"], true, "{answer}");
    assert_eq!(answer["conversions"][0]["unconvertible"], 12);
    assert_eq!(answer["rules"][0]["counted"], false, "{answer}");
    // The budget was cut at the second count: the third reads nothing and is not counted either.
    assert_eq!(answer["rules"][1]["counted"], false, "{answer}");
    assert_eq!(answer["rules"][1]["breaking"], 0, "{answer}");
}

#[tokio::test]
async fn check_refuses_repeated_and_conflicting_edits() {
    let server = spawn_server().await;
    let w = invoices(&server).await;
    let kind = change_kind(w.amount, &currency_kind());
    let other = change_kind(
        w.amount,
        &json!({ "kind": "number", "decimals": null, "min": null, "max": null }),
    );
    let use_edit =
        json!({ "edit": "change_use", "column": w.name, "uses": rule_use(w.name, true, false) });
    let too_many: Vec<Value> = (0..201)
        .map(|_| {
            let column = Uuid::new_v4();
            json!({ "edit": "change_use", "column": column, "uses": rule_use(column, true, false) })
        })
        .collect();

    for edits in [
        json!([kind, other]),
        json!([use_edit, use_edit]),
        json!([kind, { "edit": "remove", "id": w.amount }]),
        json!([use_edit, { "edit": "remove", "id": w.name }]),
        json!(too_many),
    ] {
        let (status, body) = check(&server, &w.root, w.list, 1, edits).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "invalid_structure");
    }
    // One of each on different columns is fine.
    let (status, body) = check(&server, &w.root, w.list, 1, json!([kind, use_edit])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// ---- Saving a list's structure (D193) ----

async fn save(
    server: &Site,
    user: &TestUser,
    list: Uuid,
    type_version: u32,
    edits: Value,
    save: Value,
) -> (StatusCode, Value) {
    call(
        server,
        user,
        Method::PUT,
        &format!("/api/lists/{list}/structure"),
        Some(json!({ "type_version": type_version, "edits": edits, "save": save })),
    )
    .await
}

fn new_type(name: &str) -> Value {
    json!({ "new_type": { "name": name } })
}

fn update_type() -> Value {
    json!({ "update_type": {} })
}

/// An edit that adds a text column made with the edit.
fn add_new_text(column: Uuid, name: &str) -> Value {
    json!({
        "edit": "add_field",
        "column": {
            "source": "new",
            "name": name,
            "description": "",
            "group": "General",
            "kind": text_kind(),
        },
        "uses": field(column),
    })
}

/// The ids of the fields of a list's resolved type, in order.
fn resolved_columns(list: &Value) -> Vec<Value> {
    list["resolved"]["root"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| field["column"]["id"].clone())
        .collect()
}

fn resolved_names(list: &Value) -> Vec<String> {
    list["resolved"]["root"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| field["column"]["name"].as_str().unwrap().to_owned())
        .collect()
}

async fn show_list(server: &Site, user: &TestUser, list: Uuid) -> Value {
    let (status, body) = call(
        server,
        user,
        Method::GET,
        &format!("/api/lists/{list}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Purchase orders: an organisation type used by a list on each of two sites.
struct Purchasing {
    root: TestUser,
    manager: TestUser,
    site_a: String,
    site_b: String,
    number: Uuid,
    supplier: Uuid,
    po: Uuid,
    list_a: Uuid,
    list_b: Uuid,
}

async fn purchasing(server: &Site) -> Purchasing {
    let root = server.admin("Root").await;
    let manager = server.user("Manny").await;
    let site_a = make_site(server, &root, "Melbourne").await;
    let site_b = make_site(server, &root, "Sydney").await;
    grant(server, &root, &site_b, &manager, "owner").await;
    let (number, supplier) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(server, &root, None, number, "Number", text_kind()).await;
    new_column(server, &root, None, supplier, "Supplier", text_kind()).await;
    let po = make_type(
        server,
        &root,
        None,
        "Purchase order",
        None,
        &[number, supplier],
    )
    .await;
    let list_a = make_list(server, &root, &site_a, "Orders", po).await;
    let list_b = make_list(server, &root, &site_b, "Orders", po).await;
    Purchasing {
        root,
        manager,
        site_a,
        site_b,
        number,
        supplier,
        po,
        list_a,
        list_b,
    }
}

#[tokio::test]
async fn add_cost_centre_as_new_derived_type() {
    let server = spawn_server().await;
    let w = purchasing(&server).await;
    let cost_centre = Uuid::new_v4();
    let before_b = show_list(&server, &w.manager, w.list_b).await;
    assert_eq!(before_b["type"]["id"], json!(w.po));

    // The manager of site B adds Cost centre to their list and saves it as a type of its own.
    let (status, saved) = save(
        &server,
        &w.manager,
        w.list_b,
        1,
        json!([add_new_text(cost_centre, "Cost centre")]),
        new_type("Purchase order (Sydney)"),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{saved}");
    let new_id = Uuid::parse_str(saved["type"]["id"].as_str().unwrap()).unwrap();
    assert_ne!(new_id, w.po);
    assert_eq!(saved["type"]["version"], 1, "{saved}");
    assert_eq!(saved["job"], Value::Null, "{saved}");
    // The answer describes the list as it is now.
    assert_eq!(saved["list"]["id"], json!(w.list_b), "{saved}");
    assert_eq!(saved["list"]["type"]["id"], json!(new_id), "{saved}");
    assert_eq!(saved["list"]["type"]["name"], "Purchase order (Sydney)");
    assert_eq!(
        resolved_names(&saved["list"]),
        ["Number", "Supplier", "Cost centre"],
        "{saved}"
    );
    // The new type is derived from Purchase order, belongs to site B, and says what differs.
    let (status, record) = call(
        &server,
        &w.manager,
        Method::GET,
        &format!("/api/types/{new_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert_eq!(record["record"]["parent"], json!(w.po));
    assert_eq!(record["record"]["level"], json!({ "site": w.site_b }));
    assert_eq!(record["record"]["fields"], json!([]));
    assert_eq!(record["record"]["changes"].as_array().unwrap().len(), 1);
    // Cost centre is a column of site B; the organisation's type and site A's list are as before.
    let (_, columns) = call(
        &server,
        &w.manager,
        Method::GET,
        &format!("/api/columns?site={}", w.site_b),
        None,
    )
    .await;
    let made = columns
        .as_array()
        .unwrap()
        .iter()
        .find(|column| column["id"] == json!(cost_centre))
        .unwrap();
    assert_eq!(made["level"], json!({ "site": w.site_b }));
    assert_eq!(made["name"], "Cost centre");
    let list_a = show_list(&server, &w.root, w.list_a).await;
    assert_eq!(list_a["type"]["id"], json!(w.po));
    assert_eq!(resolved_names(&list_a), ["Number", "Supplier"]);
    // Git holds the list's new type.
    let record = server.store().read_list_record(w.list_b).unwrap().unwrap();
    assert_eq!(record.content_type, new_id);

    // The list takes values for the new column.
    let (status, item) = call(
        &server,
        &w.manager,
        Method::POST,
        &format!("/api/lists/{}/items", w.list_b),
        Some(json!({
            "values": { (w.number.to_string()): "PO-1", (cost_centre.to_string()): "CC-9" },
            "groups": {},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{item}");
    let item_id = item["item"]["id"].as_str().unwrap().to_owned();

    // Then the organisation's administrator adds Approved by to Purchase order.
    let approved = Uuid::new_v4();
    new_column(&server, &w.root, None, approved, "Approved by", text_kind()).await;
    let (status, changed) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.po),
        Some(json!({
            "version": 1,
            "fields": [field(w.number), field(w.supplier), field(approved)],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");

    // Site B's list has both, and keeps its Cost centre and its item.
    let list_b = show_list(&server, &w.manager, w.list_b).await;
    assert_eq!(list_b["type"]["id"], json!(new_id), "{list_b}");
    assert_eq!(
        resolved_names(&list_b),
        ["Number", "Supplier", "Approved by", "Cost centre"],
        "{list_b}"
    );
    let (status, kept) = call(
        &server,
        &w.manager,
        Method::GET,
        &format!("/api/lists/{}/items/{item_id}", w.list_b),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(kept["item"]["values"][cost_centre.to_string()], "CC-9");
    // Site A's list has Approved by, and never Cost centre.
    let list_a = show_list(&server, &w.root, w.list_a).await;
    assert_eq!(
        resolved_names(&list_a),
        ["Number", "Supplier", "Approved by"],
        "{list_a}"
    );
}

#[tokio::test]
async fn update_type_reaches_every_list() {
    let server = spawn_server().await;
    let w = purchasing(&server).await;
    // A derived type with a list of its own, on site A.
    let rush = make_type(&server, &w.root, None, "Rush order", Some(w.po), &[]).await;
    let list_rush = make_list(&server, &w.root, &w.site_a, "Rush", rush).await;
    let cost_centre = Uuid::new_v4();

    let (status, saved) = save(
        &server,
        &w.root,
        w.list_a,
        1,
        json!([add_new_text(cost_centre, "Cost centre")]),
        update_type(),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        saved["type"],
        json!({ "id": w.po, "version": 2 }),
        "{saved}"
    );
    assert_eq!(saved["job"], Value::Null, "{saved}");
    assert_eq!(saved["list"]["type"]["version"], 2, "{saved}");
    // The type's own lists on both sites and the derived type's list all have the column.
    for list in [w.list_a, w.list_b, list_rush] {
        let shown = show_list(&server, &w.root, list).await;
        assert_eq!(
            resolved_names(&shown),
            ["Number", "Supplier", "Cost centre"],
            "{shown}"
        );
    }
    // The type is an organisation type, so the new column is an organisation column.
    let (_, columns) = call(&server, &w.root, Method::GET, "/api/columns", None).await;
    let made = columns
        .as_array()
        .unwrap()
        .iter()
        .find(|column| column["id"] == json!(cost_centre))
        .unwrap();
    assert_eq!(made["level"], "org");
    let (_, record) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/types/{}", w.po),
        None,
    )
    .await;
    assert_eq!(record["record"]["fields"].as_array().unwrap().len(), 3);
    assert_eq!(record["record"]["version"], 2);
    // No list changed type.
    assert_eq!(
        show_list(&server, &w.root, w.list_b).await["type"]["id"],
        json!(w.po)
    );
    // A derived type's own update keeps what its parent gives it, and changes only its own.
    let rush_note = Uuid::new_v4();
    let (status, saved) = save(
        &server,
        &w.root,
        list_rush,
        1,
        json!([add_new_text(rush_note, "Rush note")]),
        update_type(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["type"]["id"], json!(rush));
    assert_eq!(
        resolved_names(&saved["list"]),
        ["Number", "Supplier", "Cost centre", "Rush note"],
        "{saved}"
    );
    assert_eq!(
        resolved_names(&show_list(&server, &w.root, w.list_a).await),
        ["Number", "Supplier", "Cost centre"]
    );
}

#[tokio::test]
async fn update_type_refused_without_manage_type() {
    let server = spawn_server().await;
    let w = purchasing(&server).await;
    let cost_centre = Uuid::new_v4();
    let edits = json!([add_new_text(cost_centre, "Cost centre")]);

    // The manager of site B manages the list but not an organisation type.
    let (status, body) = save(
        &server,
        &w.manager,
        w.list_b,
        1,
        edits.clone(),
        update_type(),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (_, columns) = call(&server, &w.root, Method::GET, "/api/columns", None).await;
    assert!(
        columns
            .as_array()
            .unwrap()
            .iter()
            .all(|column| column["id"] != json!(cost_centre)),
        "nothing was written: {columns}"
    );
    assert_eq!(
        show_list(&server, &w.root, w.list_b).await["type"]["version"],
        1
    );
    // The same edits are fine as a new type of their own.
    let (status, body) = save(
        &server,
        &w.manager,
        w.list_b,
        1,
        edits.clone(),
        new_type("Purchase order (Sydney)"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Someone who may only edit items, and someone who cannot see the list, are refused too.
    let editor = server.user("Eddie").await;
    grant(&server, &w.root, &w.site_a, &editor, "editor").await;
    let stranger = server.user("Sam").await;
    let (status, _) = save(&server, &editor, w.list_a, 1, edits.clone(), update_type()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = save(&server, &stranger, w.list_a, 1, edits, update_type()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A type of the site itself may be updated by the site's manager.
    let (site_label, site_cost) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(
        &server,
        &w.root,
        Some(&w.site_b),
        site_label,
        "Label",
        text_kind(),
    )
    .await;
    let site_type = make_type(
        &server,
        &w.root,
        Some(&w.site_b),
        "Site costs",
        None,
        &[site_label],
    )
    .await;
    let site_list = make_list(&server, &w.root, &w.site_b, "Costs", site_type).await;
    let (status, body) = save(
        &server,
        &w.manager,
        site_list,
        1,
        json!([add_new_text(site_cost, "Amount")]),
        update_type(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["type"], json!({ "id": site_type, "version": 2 }));
    let (_, columns) = call(
        &server,
        &w.manager,
        Method::GET,
        &format!("/api/columns?site={}", w.site_b),
        None,
    )
    .await;
    let made = columns
        .as_array()
        .unwrap()
        .iter()
        .find(|column| column["id"] == json!(site_cost))
        .unwrap();
    assert_eq!(made["level"], json!({ "site": w.site_b }));
}

/// Makes the lists copy to their end, a step at a time.
async fn finish(state: &AppState) {
    for _ in 0..2000 {
        if !advance(state).await.unwrap() {
            return;
        }
    }
    panic!("the migration never stopped working");
}

async fn migrations_of(server: &Site, list: Uuid) -> i64 {
    sqlx::query_scalar("select count(*) from list_migrations where list_id = $1")
        .bind(list)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn change_kind_as_new_type_migrates_only_this_list() {
    let server = spawn_server_config_without_workers(|c| c.list_migration.copy_batch = 3).await;
    let w = invoices(&server).await;
    let other = make_list(&server, &w.root, &w.site, "Other invoices", w.content_type).await;
    let mut items = Vec::new();
    for (index, amount) in ["1", "2", "n/a", "4", "5", "6", "7"].iter().enumerate() {
        items.push(add_invoice(&server, &w, w.list, &format!("A{index}"), amount).await);
    }
    for index in 0..4 {
        add_invoice(&server, &w, other, &format!("B{index}"), "9").await;
    }
    let state = server.app_state().await;

    let (status, saved) = save(
        &server,
        &w.root,
        w.list,
        1,
        json!([change_kind(w.amount, &currency_kind())]),
        new_type("Invoice (currency)"),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{saved}");
    // There is copying, so there is a job, with this list alone.
    let job = saved["job"].as_str().unwrap().to_owned();
    let new_id = Uuid::parse_str(saved["type"]["id"].as_str().unwrap()).unwrap();
    let (status, progress) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/types/{new_id}/progress"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{progress}");
    assert_eq!(progress["job"], json!(job), "{progress}");
    assert_eq!(progress["of"], 1, "{progress}");
    assert_eq!(progress["lists"][0]["id"], json!(w.list));
    // Until the switch the list is served with the column it had.
    let shown = show_list(&server, &w.root, w.list).await;
    assert_eq!(shown["type"]["id"], json!(new_id));
    assert_eq!(resolved_columns(&shown)[1], json!(w.amount), "{shown}");

    finish(&state).await;

    // The list has a new column of the same name, and its values converted; "n/a" is flagged.
    let shown = show_list(&server, &w.root, w.list).await;
    let columns = resolved_columns(&shown);
    assert_ne!(columns[1], json!(w.amount), "{shown}");
    assert_eq!(resolved_names(&shown), ["Name", "Amount"], "{shown}");
    assert_eq!(
        shown["resolved"]["root"]["fields"][1]["column"]["kind"]["kind"],
        "currency"
    );
    let new_column_id = columns[1].as_str().unwrap().to_owned();
    let (status, page) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let amount_of = |item: Uuid| {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|shown| shown["id"] == json!(item))
            .map(|shown| shown["values"][&new_column_id].clone())
            .unwrap()
    };
    assert_eq!(amount_of(items[0]), "1.00", "{page}");
    assert_eq!(amount_of(items[6]), "7.00", "{page}");
    assert!(amount_of(items[2]).is_null(), "{page}");
    let flagged: i64 =
        sqlx::query_scalar("select count(*) from list_item_flags where list_id = $1")
            .bind(w.list)
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap();
    assert_eq!(flagged, 1);

    // The other list of the type was not touched: no migration, same type, same column.
    assert_eq!(migrations_of(&server, other).await, 0);
    assert_eq!(migrations_of(&server, w.list).await, 1);
    let untouched = show_list(&server, &w.root, other).await;
    assert_eq!(
        untouched["type"]["id"],
        json!(w.content_type),
        "{untouched}"
    );
    assert_eq!(resolved_columns(&untouched)[1], json!(w.amount));
    let (status, page) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{other}/items"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["items"][0]["values"][w.amount.to_string()],
        "9",
        "{page}"
    );
    // The shared column is as it was (D219): still text.
    let (_, columns) = call(&server, &w.root, Method::GET, "/api/columns", None).await;
    let old = columns
        .as_array()
        .unwrap()
        .iter()
        .find(|column| column["id"] == json!(w.amount))
        .unwrap();
    assert_eq!(old["kind"]["kind"], "text");
}

#[tokio::test]
async fn stale_type_version_is_409() {
    let server = spawn_server().await;
    let w = purchasing(&server).await;
    let edits = json!([add_new_text(Uuid::new_v4(), "Cost centre")]);

    for choice in [update_type(), new_type("Purchase order (Sydney)")] {
        let (status, body) = save(&server, &w.root, w.list_b, 7, edits.clone(), choice).await;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "type_changed");
    }
    // The type moves on after the edits were made: the same refusal, and nothing is written.
    let (status, body) = call(
        &server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.po),
        Some(json!({ "version": 1, "name": "Purchase orders" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for choice in [update_type(), new_type("Purchase order (Sydney)")] {
        let (status, body) = save(&server, &w.root, w.list_b, 1, edits.clone(), choice).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "type_changed");
    }
    let (_, types) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/types?site={}", w.site_b),
        None,
    )
    .await;
    assert_eq!(types.as_array().unwrap().len(), 1, "{types}");
    assert_eq!(
        show_list(&server, &w.root, w.list_b).await["type"]["id"],
        json!(w.po)
    );
}

#[tokio::test]
async fn new_type_name_taken_is_422() {
    let server = spawn_server().await;
    let w = purchasing(&server).await;
    let edit = |name: &str| json!([add_new_text(Uuid::new_v4(), name)]);

    // An organisation type's name, in any case, is taken on every site.
    for name in ["Purchase order", "purchase ORDER"] {
        let (status, body) = save(
            &server,
            &w.root,
            w.list_b,
            1,
            edit("Cost centre"),
            new_type(name),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "name_taken");
    }
    let (status, body) = save(
        &server,
        &w.root,
        w.list_b,
        1,
        edit("Cost centre"),
        new_type("Purchase order (Sydney)"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A name a type of the same site has is taken, in any case; the same name on another site
    // is free.
    let second = make_list(&server, &w.root, &w.site_b, "More orders", w.po).await;
    let (status, body) = save(
        &server,
        &w.root,
        second,
        1,
        edit("Other"),
        new_type("Purchase order (SYDNEY)"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "name_taken");
    let (status, body) = save(
        &server,
        &w.root,
        w.list_a,
        1,
        edit("Other"),
        new_type("Purchase order (Sydney)"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Nothing was made by the refusals: the failed saves left their columns out too.
    let (_, columns) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/columns?site={}", w.site_b),
        None,
    )
    .await;
    let names: Vec<&str> = columns
        .as_array()
        .unwrap()
        .iter()
        .filter(|column| column["level"] != "org")
        .map(|column| column["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Cost centre"], "{columns}");
}

#[tokio::test]
async fn list_type_change_is_in_git_and_survives_rebuild() {
    let server = spawn_server().await;
    let w = purchasing(&server).await;
    let state = server.app_state().await;
    let cost_centre = Uuid::new_v4();
    let (status, saved) = save(
        &server,
        &w.root,
        w.list_b,
        1,
        json!([add_new_text(cost_centre, "Cost centre")]),
        new_type("Purchase order (Sydney)"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let new_id = Uuid::parse_str(saved["type"]["id"].as_str().unwrap()).unwrap();
    let (status, item) = call(
        &server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list_b),
        Some(json!({
            "values": { (w.number.to_string()): "PO-7", (cost_centre.to_string()): "CC-1" },
            "groups": {},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{item}");
    let item_id = item["item"]["id"].as_str().unwrap().to_owned();

    // Git: the list's record names the new type, in its own commit on the list's ref, and the
    // schema holds the type and the column.
    let store = server.store();
    let record = store.read_list_record(w.list_b).unwrap().unwrap();
    assert_eq!(record.content_type, new_id);
    assert_eq!(
        store
            .read_list_record(w.list_a)
            .unwrap()
            .unwrap()
            .content_type,
        w.po
    );
    let (columns, types) = store.read_schema().unwrap();
    assert!(columns.iter().any(|column| column.id == cost_centre));
    let made = types.iter().find(|record| record.id == new_id).unwrap();
    assert_eq!(made.parent, Some(w.po));

    // Lose the database's idea of the list's type (as if it died before the mirror step), the
    // new type and column rows, and the list's table; Git rebuilds all of them, by the same
    // reconcile that runs at start-up.
    let pool = server.records_db().test_pool().clone();
    sqlx::query("update lists set content_type = $2, synced_tip = null where id = $1")
        .bind(w.list_b)
        .bind(w.po)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("delete from list_column_map where column_id = $1")
        .bind(cost_centre)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("delete from content_types where id = $1")
        .bind(new_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("delete from list_columns_def where id = $1")
        .bind(cost_centre)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update schema_sync set synced_tip = null")
        .execute(&pool)
        .await
        .unwrap();
    let table_no: i32 = sqlx::query_scalar("select table_no from lists where id = $1")
        .bind(w.list_b)
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop table lt_{table_no} cascade"
    )))
    .execute(server.records_db().test_pool())
    .await
    .unwrap();
    let report = server::lists::reconcile::reconcile(&state).await.unwrap();
    assert!(report.failed.is_empty(), "{report:?}");

    let rows: i64 = sqlx::query_scalar(
        "select (select count(*) from content_types where id = $1) \
              + (select count(*) from list_columns_def where id = $2)",
    )
    .bind(new_id)
    .bind(cost_centre)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 2, "the type and the column are back");
    let content_type: Uuid = sqlx::query_scalar("select content_type from lists where id = $1")
        .bind(w.list_b)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(content_type, new_id);
    let shown = show_list(&server, &w.root, w.list_b).await;
    assert_eq!(shown["type"]["id"], json!(new_id), "{shown}");
    assert_eq!(
        resolved_names(&shown),
        ["Number", "Supplier", "Cost centre"],
        "{shown}"
    );
    let (status, kept) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item_id}", w.list_b),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(kept["item"]["values"][cost_centre.to_string()], "CC-1");
    let (status, page) = call(
        &server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items", w.list_b),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["items"][0]["values"][cost_centre.to_string()],
        "CC-1",
        "{page}"
    );
}

async fn synced_schema_tip(server: &Site) -> Option<String> {
    sqlx::query_scalar("select synced_tip from schema_sync where only_row")
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn failed_database_step_takes_the_new_type_back() {
    let server = spawn_server().await;
    let w = purchasing(&server).await;
    let pool = server.records_db().test_pool().clone();
    let (columns_before, types_before) = server.store().read_schema().unwrap();
    let tip_before = server.store().schema_tip().unwrap().unwrap().to_string();
    let list_tip_before = server.store().list_tip(w.list_b).unwrap();
    // The database refuses to move the list to another type.
    sqlx::query(
        "create function sc_fail_switch() returns trigger language plpgsql as \
         $$ begin raise exception 'forced failure'; end $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "create trigger sc_fail before update of content_type on lists \
         for each row execute function sc_fail_switch()",
    )
    .execute(&pool)
    .await
    .unwrap();
    // A kind change, so that a job would have been made with the type.
    let edits = json!([change_kind(w.number, &currency_kind())]);

    let (status, body) = save(
        &server,
        &w.manager,
        w.list_b,
        1,
        edits.clone(),
        new_type("Purchase order (Sydney)"),
    )
    .await;

    assert!(status.is_server_error(), "{status} {body}");
    // Git: neither the type nor the column remains; the list still names its old type.
    let (columns, types) = server.store().read_schema().unwrap();
    assert_eq!(columns.len(), columns_before.len());
    assert_eq!(types.len(), types_before.len());
    assert!(
        types
            .iter()
            .all(|record| record.name != "Purchase order (Sydney)")
    );
    assert_eq!(
        server
            .store()
            .read_list_record(w.list_b)
            .unwrap()
            .unwrap()
            .content_type,
        w.po
    );
    // The take-backs are commits on top: the schema tip moved, and the mirror says where it is.
    let tip_after = server.store().schema_tip().unwrap().unwrap().to_string();
    assert_ne!(tip_after, tip_before);
    assert_eq!(synced_schema_tip(&server).await, Some(tip_after));
    assert_ne!(server.store().list_tip(w.list_b).unwrap(), list_tip_before);
    // PostgreSQL: no type, no job, the list unchanged.
    let made: i64 = sqlx::query_scalar(
        "select (select count(*) from content_types where name = 'Purchase order (Sydney)') \
              + (select count(*) from structure_jobs)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(made, 0);
    let shown = show_list(&server, &w.root, w.list_b).await;
    assert_eq!(shown["type"]["id"], json!(w.po), "{shown}");

    // Once the database works again, the same save goes through.
    sqlx::query("drop trigger sc_fail on lists")
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = save(
        &server,
        &w.manager,
        w.list_b,
        1,
        edits,
        new_type("Purchase order (Sydney)"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["job"].is_string(), "{body}");
}

#[tokio::test]
async fn kind_change_converts_the_default() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = make_site(&server, &root, "Finance").await;
    let (amount, code) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(&server, &root, None, amount, "Amount", text_kind()).await;
    new_column(&server, &root, None, code, "Code", text_kind()).await;
    let with_default = |column: Uuid, default: &str| {
        let mut value = field(column);
        value["default"] = json!(default);
        value
    };
    let type_id = Uuid::new_v4();
    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": type_id,
            "name": "Invoice",
            "description": "",
            "parent": null,
            "fields": [with_default(amount, "12.5"), with_default(code, "n/a")],
            "groups": [],
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let list = make_list(&server, &root, &site, "Invoices", type_id).await;

    let (status, body) = save(
        &server,
        &root,
        list,
        1,
        json!([
            change_kind(amount, &currency_kind()),
            change_kind(code, &currency_kind()),
        ]),
        update_type(),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, record) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/types/{type_id}"),
        None,
    )
    .await;
    let fields = record["record"]["fields"].as_array().unwrap();
    // The default that converts is kept as a currency value; the one that does not is dropped.
    assert!(
        fields[0]["default"]
            .as_str()
            .is_some_and(|text| text.contains("12.5")),
        "{record}"
    );
    assert!(fields[1]["default"].is_null(), "{record}");
}

#[tokio::test]
async fn replaced_field_keeps_its_place() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let site = make_site(&server, &root, "Finance").await;
    let (name, amount, note) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    new_column(&server, &root, None, name, "Name", text_kind()).await;
    new_column(&server, &root, None, amount, "Amount", text_kind()).await;
    new_column(&server, &root, None, note, "Note", text_kind()).await;
    let base = make_type(&server, &root, None, "Invoice", None, &[name, amount, note]).await;
    let derived = make_type(&server, &root, None, "Rush invoice", Some(base), &[]).await;
    let rush = make_list(&server, &root, &site, "Rush", derived).await;
    let plain = make_list(&server, &root, &site, "Plain", base).await;
    let order_of = |record: &Value| -> Vec<Value> {
        record["resolved"]["root"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field["column"]["id"].clone())
            .collect()
    };

    // A derived type's update: the new column stands where Amount stood.
    let (status, body) = save(
        &server,
        &root,
        rush,
        1,
        json!([change_kind(amount, &currency_kind())]),
        update_type(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, record) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/types/{derived}"),
        None,
    )
    .await;
    let order = order_of(&record);
    assert_eq!(order.len(), 3, "{record}");
    assert_eq!(order[0], json!(name), "{record}");
    assert_ne!(order[1], json!(amount), "{record}");
    assert_eq!(order[2], json!(note), "{record}");
    assert_eq!(
        record["resolved"]["root"]["fields"][1]["column"]["name"],
        "Amount"
    );

    // A new type of a list on the base type: the same.
    let (status, body) = save(
        &server,
        &root,
        plain,
        1,
        json!([change_kind(amount, &currency_kind())]),
        new_type("Invoice (currency)"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let new_id = body["type"]["id"].as_str().unwrap().to_owned();
    let (_, record) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/types/{new_id}"),
        None,
    )
    .await;
    let order = order_of(&record);
    assert_eq!(order[0], json!(name), "{record}");
    assert_ne!(order[1], json!(amount), "{record}");
    assert_eq!(order[2], json!(note), "{record}");
}
