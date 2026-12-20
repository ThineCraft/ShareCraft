//! Saving list items through Git and generated PostgreSQL tables.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::NodeId;
use common::{Site, TestServer, TestUser, spawn_server};
use records::{NewEvent, NewSource, SourceKind, SourceMode};
use reqwest::{Method, StatusCode};
use revisions::{Author, ColumnKind, ItemRecord, ListChange, SchemaChange, Stamp, TypeRef};
use serde_json::{Map, Value, json};
use server::lists::items::changed_fields;
use uuid::Uuid;

static DATABASE_WIDE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

fn field(column: Uuid) -> Value {
    json!({
        "column": column, "required": false, "hidden": false, "default": null,
        "read_only": false, "indexed": false, "unique": false
    })
}

fn field_with_unique(column: Uuid, unique: bool) -> Value {
    let mut field = field(column);
    field["unique"] = json!(unique);
    field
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
    content_type: Uuid,
    title: Uuid,
    product: Uuid,
    quantity: Uuid,
    serial: Uuid,
    lines: Uuid,
    serials: Uuid,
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
        let product = Uuid::new_v4();
        let quantity = Uuid::new_v4();
        let serial = Uuid::new_v4();
        for (id, name, kind) in [
            (
                title,
                "Title",
                json!({ "kind": "text", "multiline": false, "max_length": 255 }),
            ),
            (
                product,
                "Product",
                json!({ "kind": "text", "multiline": false, "max_length": 255 }),
            ),
            (
                quantity,
                "Quantity",
                json!({ "kind": "number", "decimals": 0, "min": "0", "max": null }),
            ),
            (
                serial,
                "Serial",
                json!({ "kind": "text", "multiline": true, "max_length": 65536 }),
            ),
        ] {
            let (status, body) = call(
                &server,
                &root,
                Method::POST,
                "/api/columns",
                Some(json!({
                    "id": id, "name": name, "description": "", "group": "General", "kind": kind
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }
        let content_type = Uuid::new_v4();
        let lines = Uuid::new_v4();
        let serials = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/types",
            Some(json!({
                "id": content_type, "name": "Purchase order", "description": "",
                "parent": null, "fields": [field_with_unique(title, unique)], "changes": [],
                "groups": [{
                    "id": lines, "name": "Lines", "repeating": true,
                    "fields": [field(product), field(quantity)],
                    "groups": [{
                        "id": serials, "name": "Serial numbers", "repeating": true,
                        "fields": [field(serial)], "groups": []
                    }]
                }]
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
            content_type,
            title,
            product,
            quantity,
            serial,
            lines,
            serials,
        }
    }

    fn item(&self, title: &str) -> Value {
        json!({
            "values": { (self.title.to_string()): title },
            "groups": { (self.lines.to_string()): [{
                "values": { (self.product.to_string()): "Chair", (self.quantity.to_string()): "9" },
                "groups": { (self.serials.to_string()): [
                    { "values": { (self.serial.to_string()): "A" }, "groups": {} },
                    { "values": { (self.serial.to_string()): "B" }, "groups": {} }
                ] }
            }] }
        })
    }

    async fn add(&self, title: &str) -> Value {
        let (status, body) = call(
            &self.server,
            &self.root,
            Method::POST,
            &format!("/api/lists/{}/items", self.list),
            Some(self.item(title)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }
}

#[tokio::test]
async fn get_item_uses_the_postgresql_version_when_git_is_ahead() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Accepted").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let store = w.server.store();
    let tip = store.list_tip(w.list).unwrap().unwrap();
    let mut ahead = store.read_item(w.list, item).unwrap().unwrap();
    ahead.values.insert(w.title.to_string(), json!("Git ahead"));
    store
        .write_list(&ListChange {
            author: &Author {
                id: w.root.id.0.to_string(),
                name: "Root".into(),
            },
            message: &format!("list: change {item}"),
            list: w.list,
            expected_tip: Some(&tip),
            list_record: None,
            items: &[ahead],
            remove: &[],
        })
        .unwrap();

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["version"], saved["version"]);
    assert_eq!(body["item"]["values"][w.title.to_string()], "Accepted");
}

#[tokio::test]
async fn second_save_resolves_the_type_once() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let before = w.server.state().await.list_cache_stats_for_tests();

    w.add("First").await;
    let after_first = w.server.state().await.list_cache_stats_for_tests();
    w.add("Second").await;
    let after_second = w.server.state().await.list_cache_stats_for_tests();

    assert!(
        after_first.schema_reads <= before.schema_reads + 1,
        "one save may resolve the current schema once"
    );
    assert_eq!(
        after_second.schema_reads, after_first.schema_reads,
        "the second save must reuse the schema-tip cache"
    );
    assert_eq!(
        after_second.map_reads, after_first.map_reads,
        "the second save must reuse the structure-generation cache"
    );
}

#[tokio::test]
async fn cache_follows_a_type_change() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    w.add("Before").await;
    let before = w.server.state().await.list_cache_stats_for_tests();
    let added = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": added, "name": "Added", "description": "", "group": "General",
            "kind": { "kind": "text", "multiline": false, "max_length": 255 }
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
            "fields": [field(w.title), field(added)],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [field(w.product), field(w.quantity)],
                "groups": [{
                    "id": w.serials, "name": "Serial numbers", "repeating": true,
                    "fields": [field(w.serial)], "groups": []
                }]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, saved) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(json!({
            "values": {
                (w.title.to_string()): "After",
                (added.to_string()): "new schema"
            },
            "groups": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(saved["item"]["values"][added.to_string()], "new schema");
    let after = w.server.state().await.list_cache_stats_for_tests();
    assert!(
        after.schema_reads > before.schema_reads,
        "the changed schema tip must replace the cached resolution"
    );
    assert!(
        after.map_reads > before.map_reads,
        "the changed structure generation must replace the cached map"
    );
}

struct LookupFixture {
    target_list: Uuid,
    target_item: Uuid,
    lookup: Uuid,
}

async fn install_lookup(w: &World) -> LookupFixture {
    let (status, hidden_site) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Hidden" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{hidden_site}");
    let hidden_site = Uuid::parse_str(hidden_site["id"].as_str().unwrap()).unwrap();
    let target_type = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": target_type, "name": "Inventory item", "description": "", "parent": null,
            "fields": [field(w.title)], "groups": [], "changes": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, target_list) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/sites/{hidden_site}/lists"),
        Some(json!({ "name": "Inventory", "type": target_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{target_list}");
    let target_list = Uuid::parse_str(target_list["id"].as_str().unwrap()).unwrap();
    let (status, target) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{target_list}/items"),
        Some(json!({ "values": { (w.title.to_string()): "Desk" }, "groups": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let target_item = Uuid::parse_str(target["item"]["id"].as_str().unwrap()).unwrap();
    let lookup = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": lookup, "name": "Inventory item", "description": "", "group": "General",
            "kind": { "kind": "lookup", "list": target_list, "shown": w.title }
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
            "fields": [field(w.title), field(lookup)],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [field(w.product), field(w.quantity)],
                "groups": [{
                    "id": w.serials, "name": "Serial numbers", "repeating": true,
                    "fields": [field(w.serial)], "groups": []
                }]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    LookupFixture {
        target_list,
        target_item,
        lookup,
    }
}

async fn install_amount(w: &World) -> Uuid {
    let amount = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": amount, "name": "Amount", "description": "", "group": "General",
            "kind": { "kind": "currency", "code": "USD", "decimals": 2 }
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
            "version": 1, "fields": [field(w.title), field(amount)],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [field(w.product), field(w.quantity)],
                "groups": [{
                    "id": w.serials, "name": "Serial numbers", "repeating": true,
                    "fields": [field(w.serial)], "groups": []
                }]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    amount
}

#[tokio::test]
async fn history_shows_each_save_with_its_person() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let amount = install_amount(&w).await;
    let ann = w.server.user("Ann").await;
    let bob = w.server.user("Bob").await;
    grant(&w.server, &w.root, w.list, &ann, "editor").await;
    grant(&w.server, &w.root, w.list, &bob, "editor").await;
    let mut input = w.item("PO-1042");
    input["values"][amount.to_string()] = json!("10");
    let (status, first) = call(
        &w.server,
        &ann,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(input),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let item = first["item"]["id"].as_str().unwrap();
    let mut second_input = json!({
        "version": first["version"],
        "values": first["item"]["values"],
        "groups": first["item"]["groups"]
    });
    second_input["values"][amount.to_string()] = json!("12.5");
    let (status, second) = call(
        &w.server,
        &bob,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(second_input),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let third_input = json!({
        "version": second["version"],
        "values": second["item"]["values"],
        "groups": { (w.lines.to_string()): [] }
    });
    let (status, third) = call(
        &w.server,
        &ann,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(third_input),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{third}");

    let (status, history) = call(
        &w.server,
        &ann,
        Method::GET,
        &format!("/api/lists/{}/items/{item}/history", w.list),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["more"], false);
    let versions = history["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 3, "{history}");
    assert_eq!(versions[0]["version"], third["version"]);
    assert_eq!(versions[1]["version"], second["version"]);
    assert_eq!(versions[2]["version"], first["version"]);
    assert_eq!(versions[0]["by"]["name"], "Ann");
    assert_eq!(versions[1]["by"]["name"], "Bob");
    assert_eq!(versions[2]["by"]["name"], "Ann");
    assert_eq!(versions[0]["changed"], json!([w.lines]));
    assert_eq!(versions[1]["changed"], json!([amount]));
    assert!(
        versions[2]["changed"]
            .as_array()
            .unwrap()
            .contains(&json!(w.title))
    );
    assert!(
        versions[2]["changed"]
            .as_array()
            .unwrap()
            .contains(&json!(amount))
    );
    assert!(
        versions[2]["changed"]
            .as_array()
            .unwrap()
            .contains(&json!(w.lines))
    );

    let (status, old) = call(
        &w.server,
        &ann,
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
    assert_eq!(old["item"]["values"][amount.to_string()], "10.00");
    assert_eq!(old["item"]["type"]["version"], 2);
}

#[tokio::test]
async fn history_ignores_column_settings_changes() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let amount = install_amount(&w).await;
    let mut input = w.item("Before");
    input["values"][amount.to_string()] = json!("10");
    let (status, saved) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(input),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(saved["item"]["values"][amount.to_string()], "10.00");
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();

    let mut column = w
        .server
        .records_db()
        .columns(None)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.record.id == amount)
        .unwrap()
        .record;
    column.kind = ColumnKind::Currency {
        code: "USD".into(),
        decimals: 4,
    };
    let author = Author {
        id: w.root.id.0.to_string(),
        name: "Root".into(),
    };
    column.changed = Some(Stamp {
        at: "2026-12-07T12:00:00Z".into(),
        by: author.clone(),
    });
    let store = w.server.store();
    let schema_tip = store.schema_tip().unwrap();
    let schema_revision = store
        .write_schema(&SchemaChange {
            author: &author,
            message: "Change column Amount",
            expected_tip: schema_tip.as_ref(),
            columns: std::slice::from_ref(&column),
            types: &[],
            removed_columns: &[],
            removed_types: &[],
        })
        .unwrap();
    w.server
        .records_db()
        .apply_schema_change(
            std::slice::from_ref(&column),
            &[],
            w.root.id,
            &column.level,
            NewEvent {
                kind: "column.changed",
                actor: Some(w.root.id),
                subject: None,
                document: None,
                node: None,
                detail: json!({ "id": amount }),
            },
            &schema_revision.to_string(),
        )
        .await
        .unwrap();

    let mut changed: ItemRecord = serde_json::from_value(saved["item"].clone()).unwrap();
    changed.values.insert(w.title.to_string(), json!("After"));
    changed.modified = Some(Stamp {
        at: "2026-12-07T12:01:00Z".into(),
        by: author.clone(),
    });
    let list_tip = store.list_tip(w.list).unwrap().unwrap();
    let changed_revision = store
        .write_list(&ListChange {
            author: &author,
            message: &format!("list: change {item}"),
            list: w.list,
            expected_tip: Some(&list_tip),
            list_record: None,
            items: &[changed],
            remove: &[],
        })
        .unwrap();

    let (status, history) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}/history", w.list),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(
        history["versions"].as_array().unwrap().len(),
        2,
        "{history}"
    );
    assert_eq!(
        history["versions"][0]["version"],
        changed_revision.to_string()
    );
    assert_eq!(history["versions"][0]["changed"], json!([w.title]));
    assert_eq!(history["versions"][1]["version"], saved["version"]);
}

#[test]
fn missing_equals_null_in_groups() {
    let list = Uuid::new_v4();
    let item = Uuid::new_v4();
    let content_type = Uuid::new_v4();
    let group = Uuid::new_v4();
    let nested = Uuid::new_v4();
    let column = Uuid::new_v4();
    let entry = Uuid::new_v4();
    let nested_entry = Uuid::new_v4();
    let author = Author {
        id: Uuid::new_v4().to_string(),
        name: "Ann".into(),
    };
    let record = |groups: Map<String, Value>| ItemRecord {
        schema: 1,
        id: item,
        list,
        content_type: TypeRef {
            id: content_type,
            version: 1,
        },
        values: Map::new(),
        groups,
        created: Stamp {
            at: "2026-12-07T12:00:00Z".into(),
            by: author.clone(),
        },
        modified: None,
        deleted: None,
        bin_stage: None,
        purged: None,
    };
    let old = record(
        json!({
            (group.to_string()): [{
                "id": entry,
                "values": {},
                "groups": {
                    (nested.to_string()): [{
                        "id": nested_entry,
                        "values": {},
                        "groups": {}
                    }]
                }
            }]
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let new = record(
        json!({
            (group.to_string()): [{
                "id": entry,
                "values": { (column.to_string()): null },
                "groups": {
                    (nested.to_string()): [{
                        "id": nested_entry,
                        "values": { (Uuid::new_v4().to_string()): null },
                        "groups": { (Uuid::new_v4().to_string()): null }
                    }]
                }
            }]
        })
        .as_object()
        .unwrap()
        .clone(),
    );

    assert!(changed_fields(&old, &new).is_empty());
}

#[tokio::test]
async fn restore_makes_a_new_version() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("Before").await;
    let item = first["item"]["id"].as_str().unwrap();
    let mut update = w.item("After");
    update["version"] = first["version"].clone();
    let (status, second) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(update),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");

    let (status, restored) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items/{item}/restore", w.list),
        Some(json!({ "from": first["version"], "version": second["version"] })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["item"]["values"][w.title.to_string()], "Before");
    assert_ne!(restored["version"], first["version"]);
    assert_ne!(restored["version"], second["version"]);
    let (status, history) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}/history", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["versions"].as_array().unwrap().len(), 3);
    assert_eq!(history["versions"][0]["version"], restored["version"]);
}

#[tokio::test]
async fn restore_brings_back_read_only_entry_values() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("Before").await;
    let item = first["item"]["id"].as_str().unwrap();
    let mut read_only_serial = field(w.serial);
    read_only_serial["read_only"] = json!(true);
    let (status, changed_type) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1,
            "fields": [field(w.title)],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [field(w.product), field(w.quantity)],
                "groups": [{
                    "id": w.serials, "name": "Serial numbers", "repeating": true,
                    "fields": [read_only_serial], "groups": []
                }]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed_type}");
    let (status, without_entries) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "version": first["version"],
            "values": first["item"]["values"],
            "groups": { (w.lines.to_string()): [] }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{without_entries}");

    let (status, restored) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items/{item}/restore", w.list),
        Some(json!({
            "from": first["version"],
            "version": without_entries["version"]
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{restored}");
    let serials = restored["item"]["groups"][w.lines.to_string()][0]["groups"]
        [w.serials.to_string()]
    .as_array()
    .unwrap();
    assert_eq!(serials[0]["values"][w.serial.to_string()], "A");
    assert_eq!(serials[1]["values"][w.serial.to_string()], "B");
}

#[tokio::test]
async fn no_op_restore_is_unchanged() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("Already current").await;
    let item = first["item"]["id"].as_str().unwrap();

    let (status, restored) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items/{item}/restore", w.list),
        Some(json!({ "from": first["version"], "version": first["version"] })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["unchanged"], true);
    assert_eq!(restored["version"], first["version"]);
    let (status, history) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}/history", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(
        history["versions"].as_array().unwrap().len(),
        1,
        "{history}"
    );
}

#[tokio::test]
async fn page_names_who_saved() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let ann = w.server.user("Ann").await;
    let bob = w.server.user("Bob").await;
    grant(&w.server, &w.root, w.list, &ann, "editor").await;
    grant(&w.server, &w.root, w.list, &bob, "editor").await;
    let (status, first) = call(
        &w.server,
        &ann,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(w.item("Named savers")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let item = first["item"]["id"].as_str().unwrap();
    let (status, second) = call(
        &w.server,
        &bob,
        Method::PATCH,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "version": first["version"],
            "values": { (w.title.to_string()): "Saved by Bob" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");

    let (status, page) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"][0]["created"]["by"]["name"], "Ann");
    assert_eq!(page["items"][0]["modified"]["by"]["name"], "Bob");

    let (status, query) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/query", w.list),
        Some(json!({
            "view": null,
            "filters": [],
            "sort": [],
            "offset": 0,
            "limit": 25,
            "tz": "UTC"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{query}");
    assert_eq!(query["items"][0]["created"]["by"]["name"], "Ann");
    assert_eq!(query["items"][0]["modified"]["by"]["name"], "Bob");
}

#[tokio::test]
async fn restore_from_a_stale_version_is_409() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("Before").await;
    let item = first["item"]["id"].as_str().unwrap();
    let mut update = w.item("Current");
    update["version"] = first["version"].clone();
    let (status, second) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(update),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items/{item}/restore", w.list),
        Some(json!({ "from": first["version"], "version": first["version"] })),
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "item_changed");
    assert_eq!(body["item"]["values"][w.title.to_string()], "Current");
}

#[tokio::test]
async fn version_of_taken_back_save_is_404() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::with_unique_title(true).await;
    let first = w.add("free").await;
    w.add("taken").await;
    let item = Uuid::parse_str(first["item"]["id"].as_str().unwrap()).unwrap();
    let mut refused = w.item("taken");
    refused["version"] = first["version"].clone();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(refused),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let raw = w
        .server
        .store()
        .item_history(w.list, item, None, 10)
        .unwrap();
    let refused_version = raw
        .iter()
        .find(|version| version.message == format!("list: change {item}"))
        .expect("refused save")
        .revision
        .to_string();

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!(
            "/api/lists/{}/items/{item}/versions/{refused_version}",
            w.list
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, history) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}/history", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["versions"].as_array().unwrap().len(), 1);
    assert_eq!(history["versions"][0]["version"], first["version"]);
}

#[tokio::test]
async fn restore_of_another_items_version_is_404() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("first").await;
    let second = w.add("second").await;
    let item = second["item"]["id"].as_str().unwrap();

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items/{item}/restore", w.list),
        Some(json!({
            "from": first["version"],
            "version": second["version"]
        })),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn history_pages_with_before() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("One").await;
    let item = first["item"]["id"].as_str().unwrap();
    let mut update = w.item("Two");
    update["version"] = first["version"].clone();
    let (status, second) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(update),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let mut update = w.item("Three");
    update["version"] = second["version"].clone();
    let (status, third) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(update),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{third}");

    let (status, page) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}/history?limit=2", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["more"], true);
    assert_eq!(page["versions"][0]["version"], third["version"]);
    assert_eq!(page["versions"][1]["version"], second["version"]);
    let before = page["versions"][1]["version"].as_str().unwrap();
    let (status, older) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!(
            "/api/lists/{}/items/{item}/history?limit=2&before={before}",
            w.list
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{older}");
    assert_eq!(older["more"], false);
    assert_eq!(older["versions"].as_array().unwrap().len(), 1);
    assert_eq!(older["versions"][0]["version"], first["version"]);
}

#[tokio::test]
async fn add_purchase_order_with_lines_and_serials() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("PO-1042").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        w.server
            .store()
            .read_item(w.list, item)
            .unwrap()
            .unwrap()
            .values[&w.title.to_string()],
        "PO-1042"
    );
    let physicals: Vec<String> = sqlx::query_scalar(
        "select physical from list_group_map where list_id = $1 and physical is not null order by physical",
    ).bind(w.list).fetch_all(w.server.records_db().test_pool()).await.unwrap();
    let mut rows = 0_i64;
    for table in physicals {
        rows += sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
            "select count(*) from {table} where item_id = $1"
        )))
        .bind(item)
        .fetch_one(w.server.records_db().test_pool())
        .await
        .unwrap();
    }
    assert_eq!(rows, 3);
}

#[tokio::test]
async fn nested_entries_keep_ids_through_reorder() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("PO").await;
    let item = &first["item"];
    let id = item["id"].as_str().unwrap();
    let line = &item["groups"][w.lines.to_string()][0];
    let mut serials = line["groups"][w.serials.to_string()]
        .as_array()
        .unwrap()
        .clone();
    serials.reverse();
    let body = json!({
        "version": first["version"], "values": item["values"],
        "groups": { (w.lines.to_string()): [{ "id": line["id"], "values": line["values"],
            "groups": { (w.serials.to_string()): serials } }] }
    });
    let (status, changed) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{id}", w.list),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        changed["item"]["groups"][w.lines.to_string()][0]["groups"][w.serials.to_string()][0]["id"],
        serials[0]["id"]
    );
    let serial_table: String = sqlx::query_scalar(
        "select physical from list_group_map where list_id = $1 and group_id = $2",
    )
    .bind(w.list)
    .bind(w.serials)
    .fetch_one(w.server.records_db().test_pool())
    .await
    .unwrap();
    let mirrored: Vec<(Uuid, Option<Uuid>, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select id, parent_entry_id, pos from {serial_table} where item_id = $1 order by pos"
    )))
    .bind(Uuid::parse_str(id).unwrap())
    .fetch_all(w.server.records_db().test_pool())
    .await
    .unwrap();
    assert_eq!(mirrored.len(), 2);
    assert_eq!(mirrored[0].0.to_string(), serials[0]["id"]);
    assert_eq!(mirrored[1].0.to_string(), serials[1]["id"]);
    assert_eq!(
        mirrored[0].1.map(|id| id.to_string()),
        line["id"].as_str().map(str::to_owned)
    );
    assert_eq!(mirrored[1].1, mirrored[0].1);
    assert_eq!([mirrored[0].2, mirrored[1].2], [0, 1]);
}

#[tokio::test]
async fn patch_changes_one_field_and_keeps_groups() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Before").await;
    let id = saved["item"]["id"].as_str().unwrap();

    let (status, changed) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &format!("/api/lists/{}/items/{id}", w.list),
        Some(json!({
            "values": { (w.title.to_string()): "After" },
            "version": saved["version"]
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["item"]["values"][w.title.to_string()], "After");
    assert_eq!(changed["item"]["groups"], saved["item"]["groups"]);
}

/// What a person empties stays empty, however they do it, and only a value that is not sent gets
/// the default.
#[tokio::test]
async fn an_emptied_field_with_a_default_stays_empty() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let mut title = field(w.title);
    title["default"] = json!("Draft");
    let mut product = field(w.product);
    product["default"] = json!("Chair");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1,
            "fields": [title],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [product, field(w.quantity)],
                "groups": [{
                    "id": w.serials, "name": "Serial numbers", "repeating": true,
                    "fields": [field(w.serial)], "groups": []
                }]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (title, product) = (w.title.to_string(), w.product.to_string());
    let items = format!("/api/lists/{}/items", w.list);
    let body_of = |values: Value, line: Value| {
        json!({ "values": values, "groups": { (w.lines.to_string()): [
            { "values": line, "groups": {} }
        ] } })
    };
    let line =
        |saved: &Value| saved["item"]["groups"][w.lines.to_string()][0]["values"][&product].clone();

    // A new item: what is not sent gets the default, what is sent empty does not.
    let new = body_of(json!({}), json!({}));
    let (status, full) = call(&w.server, &w.root, Method::POST, &items, Some(new)).await;
    assert_eq!(status, StatusCode::CREATED, "{full}");
    assert_eq!(full["item"]["values"][&title], "Draft");
    assert_eq!(line(&full), "Chair");
    let emptied = body_of(json!({ &title: null }), json!({ &product: null }));
    let (status, new) = call(&w.server, &w.root, Method::POST, &items, Some(emptied)).await;
    assert_eq!(status, StatusCode::CREATED, "{new}");
    assert_eq!(new["item"]["values"][&title], Value::Null);
    assert_eq!(line(&new), Value::Null);

    // One field of an item, as a cell or a card saves it.
    let path = format!("{items}/{}", full["item"]["id"].as_str().unwrap());
    let patch = json!({ "values": { &title: null }, "version": full["version"] });
    let (status, patched) = call(&w.server, &w.root, Method::PATCH, &path, Some(patch)).await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["item"]["values"][&title], Value::Null);
    assert_eq!(line(&patched), "Chair");

    // The whole item, as the panel saves it: it reads back empty, and so does its line.
    let mut whole = json!({
        "values": patched["item"]["values"], "groups": patched["item"]["groups"],
        "version": patched["version"]
    });
    whole["groups"][w.lines.to_string()][0]["values"][&product] = Value::Null;
    let (status, body) = call(&w.server, &w.root, Method::PUT, &path, Some(whole)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, read) = call(&w.server, &w.root, Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["item"]["values"][&title], Value::Null);
    assert_eq!(line(&read), Value::Null);

    // Bringing back a version in which the title was empty leaves it empty.
    let filled = json!({ "values": { &title: "Kept" }, "version": read["version"] });
    let (status, filled) = call(&w.server, &w.root, Method::PATCH, &path, Some(filled)).await;
    assert_eq!(status, StatusCode::OK, "{filled}");
    let (status, restored) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("{path}/restore"),
        Some(json!({ "from": patched["version"], "version": filled["version"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["item"]["values"][&title], Value::Null);
}

#[tokio::test]
async fn an_item_without_people_can_be_changed() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let people = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": people, "name": "Owners", "description": "", "group": "General",
            "kind": { "kind": "person", "multiple": true, "groups": false }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({ "version": 1, "fields": [field(w.title), field(people)] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (title, people) = (w.title.to_string(), people.to_string());
    let items = format!("/api/lists/{}/items", w.list);
    let new = json!({ "values": { &title: "Before" }, "groups": {} });
    let (status, saved) = call(&w.server, &w.root, Method::POST, &items, Some(new)).await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(saved["item"]["values"].get(&people), Some(&Value::Null));

    // A cell or a card sends one field, and the server adds what is stored in the others.
    let path = format!("{items}/{}", saved["item"]["id"].as_str().unwrap());
    let patch = json!({ "values": { &title: "After" }, "version": saved["version"] });
    let (status, saved) = call(&w.server, &w.root, Method::PATCH, &path, Some(patch)).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["item"]["values"][&title], "After");
    assert_eq!(saved["item"]["values"].get(&people), Some(&Value::Null));
}

/// Nobody can empty a hidden field, so an item that holds null in one can still be saved.
#[tokio::test]
async fn a_null_in_a_hidden_required_field_becomes_the_default() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let (title, product) = (w.title.to_string(), w.product.to_string());
    let items = format!("/api/lists/{}/items", w.list);
    let set_type = async |version: u32, title: Value, product: Value| {
        let (status, body) = call(
            &w.server,
            &w.root,
            Method::PUT,
            &format!("/api/types/{}", w.content_type),
            Some(json!({
                "version": version,
                "fields": [title],
                "groups": [{
                    "id": w.lines, "name": "Lines", "repeating": true,
                    "fields": [product, field(w.quantity)],
                    "groups": [{
                        "id": w.serials, "name": "Serial numbers", "repeating": true,
                        "fields": [field(w.serial)], "groups": []
                    }]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };
    set_type(1, field(w.title), field(w.product)).await;
    let new = json!({ "values": { &title: null }, "groups": { (w.lines.to_string()): [
        { "values": { &product: null }, "groups": {} }
    ] } });
    let (status, stored) = call(&w.server, &w.root, Method::POST, &items, Some(new)).await;
    assert_eq!(status, StatusCode::CREATED, "{stored}");
    assert_eq!(stored["item"]["values"][&title], Value::Null);

    let hidden = |column: Uuid, default: &str| {
        let mut uses = field(column);
        uses["hidden"] = json!(true);
        uses["required"] = json!(true);
        uses["default"] = json!(default);
        uses
    };
    set_type(2, hidden(w.title, "Draft"), hidden(w.product, "Chair")).await;

    // The page sends the hidden values as it read them.
    let path = format!("{items}/{}", stored["item"]["id"].as_str().unwrap());
    let whole = json!({
        "values": stored["item"]["values"], "groups": stored["item"]["groups"],
        "version": stored["version"]
    });
    let (status, saved) = call(&w.server, &w.root, Method::PUT, &path, Some(whole)).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (status, read) = call(&w.server, &w.root, Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["item"]["values"][&title], "Draft");
    assert_eq!(
        read["item"]["groups"][w.lines.to_string()][0]["values"][&product],
        "Chair"
    );
}

#[tokio::test]
async fn patch_accepts_uppercase_column_id() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Before").await;
    let id = saved["item"]["id"].as_str().unwrap();
    let uppercase = w.title.to_string().to_uppercase();

    let (status, changed) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &format!("/api/lists/{}/items/{id}", w.list),
        Some(json!({
            "values": { (uppercase.clone()): "After" },
            "version": saved["version"]
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["item"]["values"][w.title.to_string()], "After");
    assert!(changed["item"]["values"].get(&uppercase).is_none());
}

#[tokio::test]
async fn patch_on_group_column_is_422() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Before").await;
    let id = saved["item"]["id"].as_str().unwrap();

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &format!("/api/lists/{}/items/{id}", w.list),
        Some(json!({
            "values": { (w.product.to_string()): "Table" },
            "version": saved["version"]
        })),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_value");
    assert_eq!(body["column"], w.product.to_string());
}

#[tokio::test]
async fn patch_read_only_column_is_422() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Before").await;
    let id = saved["item"]["id"].as_str().unwrap();
    let mut read_only_title = field(w.title);
    read_only_title["read_only"] = json!(true);
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1,
            "fields": [read_only_title],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [field(w.product), field(w.quantity)],
                "groups": [{
                    "id": w.serials, "name": "Serial numbers", "repeating": true,
                    "fields": [field(w.serial)], "groups": []
                }]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &format!("/api/lists/{}/items/{id}", w.list),
        Some(json!({
            "values": { (w.title.to_string()): "After" },
            "version": saved["version"]
        })),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_value");
    assert_eq!(body["column"], w.title.to_string());
}

#[tokio::test]
async fn patch_from_stale_version_is_409_with_version() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("Before").await;
    let id = first["item"]["id"].as_str().unwrap();
    let path = format!("/api/lists/{}/items/{id}", w.list);
    let (status, current) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &path,
        Some(json!({
            "values": { (w.title.to_string()): "Current" },
            "version": first["version"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{current}");

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &path,
        Some(json!({
            "values": { (w.title.to_string()): "Stale" },
            "version": first["version"]
        })),
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "item_changed");
    assert_eq!(body["item"]["values"][w.title.to_string()], "Current");
    assert_eq!(body["version"], current["version"]);
}

#[tokio::test]
async fn patch_makes_one_version_in_history() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("Before").await;
    let id = first["item"]["id"].as_str().unwrap();
    let (status, changed) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &format!("/api/lists/{}/items/{id}", w.list),
        Some(json!({
            "values": { (w.title.to_string()): "After" },
            "version": first["version"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");

    let (status, history) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{id}/history", w.list),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{history}");
    let versions = history["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2, "{history}");
    assert_eq!(versions[0]["version"], changed["version"]);
    assert_eq!(versions[1]["version"], first["version"]);
}

#[tokio::test]
async fn item_changed_carries_version() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("one").await;
    let id = first["item"]["id"].as_str().unwrap();
    let mut next = w.item("two");
    next["version"] = first["version"].clone();
    let (current_status, current) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{id}", w.list),
        Some(next),
    )
    .await;
    assert_eq!(current_status, StatusCode::OK, "{current}");
    let mut stale = w.item("three");
    stale["version"] = first["version"].clone();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{id}", w.list),
        Some(stale),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "item_changed");
    assert_eq!(
        body["item"]["values"][w.title.to_string()],
        current["item"]["values"][w.title.to_string()]
    );
    assert_eq!(body["version"], current["version"]);
}

#[tokio::test]
async fn concurrent_saves_one_wins() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("one").await;
    let id = first["item"]["id"].as_str().unwrap();
    let path = format!("/api/lists/{}/items/{id}", w.list);
    let mut a = w.item("a");
    a["version"] = first["version"].clone();
    let mut b = w.item("b");
    b["version"] = first["version"].clone();
    let (a, b) = tokio::join!(
        call(&w.server, &w.root, Method::PUT, &path, Some(a)),
        call(&w.server, &w.root, Method::PUT, &path, Some(b))
    );
    assert_eq!(
        [a.0, b.0]
            .iter()
            .filter(|status| status.is_success())
            .count(),
        1
    );
    assert_eq!(
        [a.0, b.0]
            .iter()
            .filter(|status| **status == StatusCode::CONFLICT)
            .count(),
        1
    );
    let winner = if a.0.is_success() { &a.1 } else { &b.1 };
    let item = Uuid::parse_str(winner["item"]["id"].as_str().unwrap()).unwrap();
    let git = w.server.store().read_item(w.list, item).unwrap().unwrap();
    let database_version = w
        .server
        .records_db()
        .item_version(w.list, item)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        git.values[&w.title.to_string()],
        winner["item"]["values"][w.title.to_string()]
    );
    assert_eq!(database_version, winner["version"]);
}

#[tokio::test]
async fn bad_values_are_refused_before_git() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let tip = w.server.store().list_tip(w.list).unwrap();
    let mut body = w.item("bad");
    body["groups"][w.lines.to_string()][0]["values"][w.quantity.to_string()] = json!(9.5);
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_value");
    assert_eq!(body["column"], w.quantity.to_string());
    assert_eq!(w.server.store().list_tip(w.list).unwrap(), tip);
}

#[tokio::test]
async fn entry_id_of_another_item_is_422() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("first").await;
    let line_id = first["item"]["groups"][w.lines.to_string()][0]["id"].clone();
    let before = w.server.store().list_tip(w.list).unwrap();
    let mut second = w.item("second");
    second["groups"][w.lines.to_string()][0]["id"] = line_id;

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(second),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_value");
    assert_eq!(body["column"], w.lines.to_string());
    assert_eq!(body["reason"], "entry_id_taken");
    let after = w.server.store().list_tip(w.list).unwrap();
    assert_eq!(after, before, "the refusal happens before Git");
    let after = after.unwrap();
    let (synced_tip, unavailable): (Option<String>, bool) =
        sqlx::query_as("select synced_tip, unavailable from lists where id = $1")
            .bind(w.list)
            .fetch_one(w.server.records_db().test_pool())
            .await
            .unwrap();
    assert_eq!(synced_tip.as_deref(), Some(after.to_string().as_str()));
    assert!(!unavailable);
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select count(*) from lt_{} where deleted_at is null",
        w.server
            .records_db()
            .list_map(w.list)
            .await
            .unwrap()
            .table_no
    )))
    .fetch_one(w.server.records_db().test_pool())
    .await
    .unwrap();
    assert_eq!(total, 1);
}

#[tokio::test]
async fn viewer_cannot_add() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let viewer = w.server.user("Viewer").await;
    grant(&w.server, &w.root, w.list, &viewer, "viewer").await;
    let (status, _) = call(
        &w.server,
        &viewer,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(w.item("no")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn editor_without_edit_cannot_change() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let writer = w.server.user("Writer").await;
    let (_, role) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/roles",
        Some(json!({ "name": "Adder", "perms": ["add"] })),
    )
    .await;
    grant(
        &w.server,
        &w.root,
        w.list,
        &writer,
        role["id"].as_str().unwrap(),
    )
    .await;
    let saved = w.add("one").await;
    let id = saved["item"]["id"].as_str().unwrap();
    let mut body = w.item("two");
    body["version"] = saved["version"].clone();
    let (status, _) = call(
        &w.server,
        &writer,
        Method::PUT,
        &format!("/api/lists/{}/items/{id}", w.list),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn lookup_to_unreadable_list_is_refused() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let fixture = install_lookup(&w).await;
    let outsider = w.server.user("Outsider").await;
    grant(&w.server, &w.root, w.list, &outsider, "editor").await;
    let mut input = w.item("PO");
    input["values"][fixture.lookup.to_string()] = json!({
        "id": fixture.target_item, "list": fixture.target_list, "shown": "Desk"
    });
    let (status, body) = call(
        &w.server,
        &outsider,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(input),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_value");
    assert_eq!(body["column"], fixture.lookup.to_string());
}

#[tokio::test]
async fn lookup_shown_text_is_stamped() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let fixture = install_lookup(&w).await;
    let mut input = w.item("PO");
    input["values"][fixture.lookup.to_string()] = json!({
        "id": fixture.target_item, "list": fixture.target_list, "shown": "Forged"
    });

    let (status, saved) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(input),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(
        saved["item"]["values"][fixture.lookup.to_string()]["shown"],
        "Desk"
    );
}

#[tokio::test]
async fn editor_without_target_read_keeps_lookup_and_saves() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let fixture = install_lookup(&w).await;
    let mut input = w.item("Before");
    input["values"][fixture.lookup.to_string()] = json!({
        "id": fixture.target_item, "list": fixture.target_list, "shown": "Desk"
    });
    let (status, saved) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(input),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    let outsider = w.server.user("Outsider").await;
    grant(&w.server, &w.root, w.list, &outsider, "editor").await;
    let mut update = json!({
        "version": saved["version"],
        "values": saved["item"]["values"],
        "groups": saved["item"]["groups"]
    });
    update["values"][w.title.to_string()] = json!("After");

    let (status, changed) = call(
        &w.server,
        &outsider,
        Method::PUT,
        &format!(
            "/api/lists/{}/items/{}",
            w.list,
            saved["item"]["id"].as_str().unwrap()
        ),
        Some(update),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        changed["item"]["values"][fixture.lookup.to_string()]["shown"],
        "Desk"
    );
}

#[tokio::test]
async fn large_item_is_413() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let huge = "x".repeat(60_000);
    let entries = (0..18)
        .map(|_| json!({ "values": { (w.serial.to_string()): huge }, "groups": {} }))
        .collect::<Vec<_>>();
    let body = json!({ "values": { (w.title.to_string()): "large" }, "groups": {
        (w.lines.to_string()): [{ "values": { (w.quantity.to_string()): "1" }, "groups": { (w.serials.to_string()): entries } }]
    }});
    let (status, _) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn page_lists_newest_first_with_total() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("first").await;
    let second = w.add("second").await;
    let (status, page) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items?offset=0&limit=1", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 2);
    assert_eq!(page["items"][0]["id"], second["item"]["id"]);
    assert_ne!(page["items"][0]["id"], first["item"]["id"]);
}

#[tokio::test]
async fn page_keeps_19_digit_currency() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let currency = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": currency, "name": "Amount", "description": "", "group": "General",
            "kind": { "kind": "currency", "code": "USD", "decimals": 4 }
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
            "version": 1, "fields": [field(w.title), field(currency)],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [field(w.product), field(w.quantity)],
                "groups": [{
                    "id": w.serials, "name": "Serial numbers", "repeating": true,
                    "fields": [field(w.serial)], "groups": []
                }]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut input = w.item("Precise");
    input["values"][currency.to_string()] = json!("999999999999999.1234");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(input),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, page) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items", w.list),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["items"][0]["values"][currency.to_string()],
        "999999999999999.1234"
    );
}

#[tokio::test]
async fn page_with_sixty_number_fields() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let mut fields = vec![field(w.title)];
    let mut expected = Vec::new();
    for number in 0..60 {
        let column = Uuid::new_v4();
        let value = format!("{number}.{:02}", number + 1);
        let (status, body) = call(
            &w.server,
            &w.root,
            Method::POST,
            "/api/columns",
            Some(json!({
                "id": column, "name": format!("Number {number}"),
                "description": "", "group": "General",
                "kind": { "kind": "number", "decimals": 2, "min": null, "max": null }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        fields.push(field(column));
        expected.push((column, value));
    }
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1, "fields": fields,
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [field(w.product), field(w.quantity)],
                "groups": [{
                    "id": w.serials, "name": "Serial numbers", "repeating": true,
                    "fields": [field(w.serial)], "groups": []
                }]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut input = w.item("Wide");
    let values = input["values"].as_object_mut().unwrap();
    for (column, value) in &expected {
        values.insert(column.to_string(), json!(value));
    }
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(input),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, page) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items", w.list),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{page}");
    for (column, value) in expected {
        assert_eq!(page["items"][0]["values"][column.to_string()], value);
    }
}

#[tokio::test]
async fn one_line_matches_both_conditions() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let mut input = w.item("PO");
    input["groups"][w.lines.to_string()][0]["values"][w.quantity.to_string()] = json!("1");
    let mut second = input["groups"][w.lines.to_string()][0].clone();
    second["values"][w.product.to_string()] = json!("Table");
    second["values"][w.quantity.to_string()] = json!("9");
    input["groups"][w.lines.to_string()]
        .as_array_mut()
        .unwrap()
        .push(second);
    let (status, saved) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(input),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let table: String = sqlx::query_scalar(
        "select physical from list_group_map where list_id = $1 and group_id = $2",
    )
    .bind(w.list)
    .bind(w.lines)
    .fetch_one(w.server.records_db().test_pool())
    .await
    .unwrap();
    let column: String = sqlx::query_scalar(
        "select physical from list_column_map where list_id = $1 and column_id = $2",
    )
    .bind(w.list)
    .bind(w.quantity)
    .fetch_one(w.server.records_db().test_pool())
    .await
    .unwrap();
    let product: String = sqlx::query_scalar(
        "select physical from list_column_map where list_id = $1 and column_id = $2",
    )
    .bind(w.list)
    .bind(w.product)
    .fetch_one(w.server.records_db().test_pool())
    .await
    .unwrap();
    let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select exists (select 1 from {table} where item_id = $1 and {product} = $2 and {column} > $3)"
    )))
    .bind(item)
    .bind("Chair")
    .bind(8_i32)
    .fetch_one(w.server.records_db().test_pool())
    .await
    .unwrap();
    assert!(!exists);
    let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select exists (select 1 from {table} where item_id = $1 and {product} = $2 and {column} > $3)"
    )))
    .bind(item)
    .bind("Table")
    .bind(8_i32)
    .fetch_one(w.server.records_db().test_pool())
    .await
    .unwrap();
    assert!(exists);
}

#[tokio::test]
async fn rebuilt_usage_matches_reserved_bytes() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::with_unique_title(true).await;
    let mut saved = w.add("First version").await;
    for title in ["Second version is longer", "Third"] {
        let mut update = json!({
            "version": saved["version"],
            "values": saved["item"]["values"],
            "groups": saved["item"]["groups"]
        });
        update["values"][w.title.to_string()] = json!(title);
        let (status, changed) = call(
            &w.server,
            &w.root,
            Method::PUT,
            &format!(
                "/api/lists/{}/items/{}",
                w.list,
                saved["item"]["id"].as_str().unwrap()
            ),
            Some(update),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        saved = changed;
    }
    let another = w.add("Taken").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let mut refused = w.item("Taken");
    refused["version"] = saved["version"].clone();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(refused),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let another_id = Uuid::parse_str(another["item"]["id"].as_str().unwrap()).unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::DELETE,
        &format!(
            "/api/lists/{}/items/{another_id}?version={}",
            w.list,
            another["version"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, restored) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{another_id}/restore", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");

    let db = w.server.records_db();
    let reserved = db.site_usage(NodeId(w.site)).await.unwrap().used;
    assert!(reserved > 0);
    sqlx::query("update site_usage set used = 0 where site_id = $1")
        .bind(w.site)
        .execute(db.test_pool())
        .await
        .unwrap();
    db.flag_usage_rebuild().await.unwrap();
    let report = server::reconcile_usage(w.server.state().await).await;
    assert!(report.rebuilt, "{report}");
    let rebuilt = db.site_usage(NodeId(w.site)).await.unwrap().used;

    assert_eq!(rebuilt, reserved);
    assert!(!db.usage_rebuild_flagged().await.unwrap());
}

#[tokio::test]
async fn unreadable_list_keeps_rebuild_flagged_and_other_sites_are_rebuilt() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    w.add("Unreadable").await;
    let (status, site) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Other team" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    let other_site = Uuid::parse_str(site["id"].as_str().unwrap()).unwrap();
    let (status, list) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/sites/{other_site}/lists"),
        Some(json!({
            "name": "Other orders", "type": w.content_type, "description": ""
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    let other_list = Uuid::parse_str(list["id"].as_str().unwrap()).unwrap();
    let (status, saved) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{other_list}/items"),
        Some(w.item("Still counted")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    let db = w.server.records_db();
    let other_reserved = db.site_usage(NodeId(other_site)).await.unwrap().used;
    assert!(other_reserved > 0);

    let repo = gix::open(w.server.library()).unwrap();
    let blob = repo.write_blob(b"not a commit").unwrap().detach();
    let list_ref = revisions::list_ref(w.list);
    repo.reference(
        list_ref.as_str(),
        blob,
        gix::refs::transaction::PreviousValue::Any,
        "test unreadable list history",
    )
    .unwrap();
    sqlx::query("update site_usage set used = 0 where site_id = any($1)")
        .bind([w.site, other_site])
        .execute(db.test_pool())
        .await
        .unwrap();
    db.flag_usage_rebuild().await.unwrap();

    let report = server::reconcile_usage(w.server.state().await).await;

    assert!(report.rebuilt, "{report}");
    assert_eq!(
        db.site_usage(NodeId(other_site)).await.unwrap().used,
        other_reserved
    );
    assert!(db.usage_rebuild_flagged().await.unwrap());
}

#[tokio::test]
async fn connecting_and_disconnecting_a_library_keeps_list_bytes() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    w.add("Counted list item").await;
    let db = w.server.records_db();
    let before = db.site_usage(NodeId(w.site)).await.unwrap().used;
    assert!(before > 0);
    let (status, library) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/sites/{}/libraries", w.site),
        Some(json!({ "name": "Mirror" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{library}");
    let library = NodeId(Uuid::parse_str(library["id"].as_str().unwrap()).unwrap());

    db.connect_source(&NewSource {
        library,
        kind: SourceKind::Github,
        owner: "octo".into(),
        repo: "docs".into(),
        branch: "main".into(),
        folder: String::new(),
        location: None,
        mode: SourceMode::ReadOnly,
        token: None,
        poll_seconds: 300,
        connected_by: w.root.id,
    })
    .await
    .unwrap();
    assert_eq!(db.site_usage(NodeId(w.site)).await.unwrap().used, before);

    db.disconnect_source(library).await.unwrap();
    assert_eq!(db.site_usage(NodeId(w.site)).await.unwrap().used, before);
}

struct SingleGroups {
    list: Uuid,
    details: Uuid,
    lines: Uuid,
    packaging: Uuid,
}

/// A second list whose type has a root-level single group and a single group nested in a
/// repeating one.
async fn install_single_groups(w: &World) -> SingleGroups {
    let content_type = Uuid::new_v4();
    let details = Uuid::new_v4();
    let lines = Uuid::new_v4();
    let packaging = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type, "name": "Visit", "description": "", "parent": null,
            "fields": [field(w.title)], "changes": [],
            "groups": [
                {
                    "id": details, "name": "Details", "repeating": false,
                    "fields": [field(w.product)], "groups": []
                },
                {
                    "id": lines, "name": "Lines", "repeating": true,
                    "fields": [field(w.quantity)],
                    "groups": [{
                        "id": packaging, "name": "Packaging", "repeating": false,
                        "fields": [field(w.serial)], "groups": []
                    }]
                }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/sites/{}/lists", w.site),
        Some(json!({ "name": "Visits", "type": content_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    SingleGroups {
        list: Uuid::parse_str(body["id"].as_str().unwrap()).unwrap(),
        details,
        lines,
        packaging,
    }
}

#[tokio::test]
async fn an_item_whose_type_has_single_groups_is_created_and_updated() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let s = install_single_groups(&w).await;
    let (status, created) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", s.list),
        Some(json!({
            "values": { (w.title.to_string()): "Visit 1" },
            "groups": {
                (s.details.to_string()): [
                    { "values": { (w.product.to_string()): "Desk" }, "groups": {} }
                ],
                (s.lines.to_string()): [{
                    "values": { (w.quantity.to_string()): "2" },
                    "groups": { (s.packaging.to_string()): [
                        { "values": { (w.serial.to_string()): "Box" }, "groups": {} }
                    ] }
                }]
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let item = created["item"]["id"].as_str().unwrap();
    let details = &created["item"]["groups"][s.details.to_string()];
    assert_eq!(details[0]["values"][w.product.to_string()], "Desk");
    let line = &created["item"]["groups"][s.lines.to_string()][0];
    assert_eq!(
        line["groups"][s.packaging.to_string()][0]["values"][w.serial.to_string()],
        "Box"
    );

    let mut groups = created["item"]["groups"].clone();
    groups[s.details.to_string()][0]["values"][w.product.to_string()] = json!("Chair");
    groups[s.lines.to_string()]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "values": { (w.quantity.to_string()): "3" },
            "groups": { (s.packaging.to_string()): [
                { "values": { (w.serial.to_string()): "Crate" }, "groups": {} }
            ] }
        }));
    let (status, updated) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", s.list),
        Some(json!({
            "version": created["version"],
            "values": created["item"]["values"],
            "groups": groups
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(
        updated["item"]["groups"][s.details.to_string()][0]["id"],
        created["item"]["groups"][s.details.to_string()][0]["id"],
        "a single group keeps its entry id"
    );
    assert_eq!(
        updated["item"]["groups"][s.lines.to_string()]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let (status, second) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", s.list),
        Some(json!({ "values": { (w.title.to_string()): "Visit 2" }, "groups": {} })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a second item gets its own single-group entries: {second}"
    );
}

#[tokio::test]
async fn first_save_after_a_single_group_is_added_to_the_type() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Before details").await;
    let item = saved["item"]["id"].as_str().unwrap();
    let note = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": note, "name": "Note", "description": "", "group": "General",
            "kind": { "kind": "text", "multiline": false, "max_length": 255 }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let details = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1,
            "fields": [field(w.title)],
            "groups": [
                {
                    "id": w.lines, "name": "Lines", "repeating": true,
                    "fields": [field(w.product), field(w.quantity)],
                    "groups": [{
                        "id": w.serials, "name": "Serial numbers", "repeating": true,
                        "fields": [field(w.serial)], "groups": []
                    }]
                },
                {
                    "id": details, "name": "Details", "repeating": false,
                    "fields": [field(note)], "groups": []
                }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, updated) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "version": saved["version"],
            "values": { (w.title.to_string()): "After details" },
            "groups": saved["item"]["groups"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert!(
        updated["item"]["groups"][details.to_string()][0]["id"].is_string(),
        "{updated}"
    );
}

fn world_groups(w: &World) -> Value {
    json!([{
        "id": w.lines, "name": "Lines", "repeating": true,
        "fields": [field(w.product), field(w.quantity)],
        "groups": [{
            "id": w.serials, "name": "Serial numbers", "repeating": true,
            "fields": [field(w.serial)], "groups": []
        }]
    }])
}

async fn put_world_type(w: &World, version: u32, fields: Vec<Value>) -> Value {
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({ "version": version, "fields": fields, "groups": world_groups(w) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Adds a text column "Note" to the type (type version 1 to 2) and returns it.
async fn add_note(w: &World) -> Uuid {
    let note = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": note, "name": "Note", "description": "", "group": "General",
            "kind": { "kind": "text", "multiline": false, "max_length": 255 }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    put_world_type(w, 1, vec![field(w.title), field(note)]).await;
    note
}

#[tokio::test]
async fn save_with_old_type_version_and_removed_field_is_409() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let note = add_note(&w).await;
    let saved = w.add("Before").await;
    let item = saved["item"]["id"].as_str().unwrap();
    let path = format!("/api/lists/{}/items/{item}", w.list);
    // The page read the type at version 2; the note is taken out of it (version 3).
    put_world_type(&w, 2, vec![field(w.title)]).await;

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &path,
        Some(json!({
            "version": saved["version"],
            "type_version": 2,
            "values": { (w.title.to_string()): "After", (note.to_string()): "Typed" },
            "groups": saved["item"]["groups"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "type_changed");
    assert_eq!(body["resolved"]["version"], 3, "{body}");
    let shown: Vec<&Value> = body["resolved"]["root"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| &field["column"]["id"])
        .collect();
    assert_eq!(shown, vec![&json!(w.title)], "{body}");

    // A one-field change that names the removed field is refused the same way.
    let (status, patched) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &path,
        Some(json!({
            "version": saved["version"],
            "type_version": 2,
            "values": { (note.to_string()): "Typed" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{patched}");
    assert_eq!(patched["error"], "type_changed");

    // Nothing was written.
    let (status, current) = call(&w.server, &w.root, Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{current}");
    assert_eq!(current["version"], saved["version"]);
    assert_eq!(current["item"]["values"][w.title.to_string()], "Before");

    // Without the version the save is accepted, as it was before the version was sent.
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &path,
        Some(json!({
            "version": saved["version"],
            "values": { (w.title.to_string()): "After", (note.to_string()): "Typed" },
            "groups": saved["item"]["groups"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn save_with_old_type_version_and_untouched_fields_saves() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let note = add_note(&w).await;
    let saved = w.add("Before").await;
    let item = saved["item"]["id"].as_str().unwrap();
    put_world_type(&w, 2, vec![field(w.title)]).await;

    // The removed field is empty in the body, so nothing the person typed is lost.
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "version": saved["version"],
            "type_version": 2,
            "values": { (w.title.to_string()): "After", (note.to_string()): null },
            "groups": saved["item"]["groups"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["item"]["values"][w.title.to_string()], "After");
    assert_eq!(body["item"]["type"]["version"], 3);

    // The version the page holds, when nothing changed, is no reason to refuse either.
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "version": body["version"],
            "type_version": 3,
            "values": { (w.title.to_string()): "Again" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn no_change_answer_carries_current_type_version() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Same").await;
    assert_eq!(saved["item"]["type"]["version"], 1);
    let item = saved["item"]["id"].as_str().unwrap();
    // A new default changes the type (version 2) and no value of the item.
    let mut titled = field(w.title);
    titled["default"] = json!("Untitled");
    put_world_type(&w, 1, vec![titled]).await;

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "version": saved["version"],
            "values": saved["item"]["values"],
            "groups": saved["item"]["groups"],
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["version"], saved["version"], "nothing was saved");
    assert_eq!(body["item"]["type"]["version"], 2, "{body}");
    assert_eq!(body["item"]["values"], saved["item"]["values"]);
}
