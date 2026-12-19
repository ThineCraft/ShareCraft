//! The check before saving a list's structure change, and the usage of a type.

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

    for edit in [
        json!({ "edit": "set_repeating", "group": group, "repeating": true }),
        json!({ "edit": "move_field", "column": w.amount, "to": null }),
    ] {
        let (status, body) = check(&server, &w.root, w.list, 1, json!([edit])).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "kind_change_not_yet");
    }
    for edit in [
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
