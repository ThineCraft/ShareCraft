//! Searching active people and lookup targets for list forms and filters.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{Site, TestServer, TestUser, spawn_server};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

static DATABASE_WIDE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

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
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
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

fn field(column: Uuid) -> Value {
    json!({
        "column": column, "required": false, "hidden": false, "default": null,
        "read_only": false, "indexed": false, "unique": false
    })
}

struct World {
    server: TestServer,
    root: TestUser,
    source: Uuid,
    target: Uuid,
    person: Uuid,
    lookup: Uuid,
    shown: Uuid,
}

impl World {
    async fn new() -> Self {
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

        let shown = Uuid::new_v4();
        let person = Uuid::new_v4();
        for (id, name, kind) in [
            (
                shown,
                "Product name",
                json!({ "kind": "text", "multiline": false, "max_length": 255 }),
            ),
            (
                person,
                "Approved by",
                json!({ "kind": "person", "multiple": false, "groups": false }),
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

        let target_type = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/types",
            Some(json!({
                "id": target_type, "name": "Inventory item", "description": "",
                "parent": null, "fields": [field(shown)], "groups": [], "changes": []
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, target) = call(
            &server,
            &root,
            Method::POST,
            &format!("/api/sites/{site}/lists"),
            Some(json!({ "name": "Inventory", "type": target_type, "description": "" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{target}");
        let target = Uuid::parse_str(target["id"].as_str().unwrap()).unwrap();

        let lookup = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/columns",
            Some(json!({
                "id": lookup, "name": "Product", "description": "", "group": "General",
                "kind": { "kind": "lookup", "list": target, "shown": shown }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let source_type = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/types",
            Some(json!({
                "id": source_type, "name": "Purchase order", "description": "",
                "parent": null, "fields": [field(person), field(lookup)],
                "groups": [], "changes": []
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, source) = call(
            &server,
            &root,
            Method::POST,
            &format!("/api/sites/{site}/lists"),
            Some(json!({ "name": "Orders", "type": source_type, "description": "" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{source}");
        let source = Uuid::parse_str(source["id"].as_str().unwrap()).unwrap();

        Self {
            server,
            root,
            source,
            target,
            person,
            lookup,
            shown,
        }
    }

    async fn add_target(&self, shown: &str) -> Uuid {
        let (status, body) = call(
            &self.server,
            &self.root,
            Method::POST,
            &format!("/api/lists/{}/items", self.target),
            Some(json!({ "values": { (self.shown.to_string()): shown }, "groups": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        Uuid::parse_str(body["item"]["id"].as_str().unwrap()).unwrap()
    }

    async fn seed_targets(&self, names: impl IntoIterator<Item = String>) -> Vec<Uuid> {
        let names = names.into_iter().collect::<Vec<_>>();
        let map = self
            .server
            .records_db()
            .list_map(self.target)
            .await
            .unwrap();
        let mapping = &map.columns[&self.shown];
        let table = records::item_table(map.table_no);
        let column = format!("c_{}", mapping.column_no);
        let ids = names.iter().map(|_| Uuid::new_v4()).collect::<Vec<_>>();
        let mut query = QueryBuilder::<Postgres>::new(format!(
            "insert into {table} (id, version, type_version, created_at, created_by, modified_at, modified_by, {column}) "
        ));
        query.push_values(ids.iter().zip(&names), |mut row, (id, name)| {
            row.push_bind(*id)
                .push_bind(format!("test-{id}"))
                .push_bind(1_i32)
                .push("now()")
                .push_bind(self.root.id.0)
                .push("now()")
                .push_bind(self.root.id.0)
                .push_bind(name);
        });
        query
            .build()
            .execute(self.server.records_db().test_pool())
            .await
            .unwrap();
        ids
    }
}

#[tokio::test]
async fn editor_finds_people_without_admin() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let editor = w.server.user("Eddie Editor").await;
    let wanted = w.server.user("Alice Target").await;
    let disabled = w.server.user("Alice Disabled").await;
    grant(&w.server, &w.root, w.source, &editor, "editor").await;
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/admin/users/{}/disable", disabled.id.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (status, body) = call(
        &w.server,
        &editor,
        Method::GET,
        &format!("/api/lists/{}/people?q=alice&column={}", w.source, w.person),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["people"],
        json!([{ "id": wanted.id.0, "name": "Alice Target" }])
    );
}

#[tokio::test]
async fn viewer_searches_only_people_in_the_list() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let viewer = w.server.user("Viewer").await;
    let named = w.server.user("Alice Named").await;
    let member = w.server.user("Alice Member").await;
    let stranger = w.server.user("Stranger").await;
    grant(&w.server, &w.root, w.source, &viewer, "viewer").await;
    grant(&w.server, &w.root, w.source, &member, "editor").await;
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.source),
        Some(json!({
            "values": { (w.person.to_string()): { "id": named.id.0 } },
            "groups": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let search = format!("/api/lists/{}/people?q=alice&column={}", w.source, w.person);

    let (status, body) = call(&w.server, &viewer, Method::GET, &search, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["people"],
        json!([{ "id": named.id.0, "name": "Alice Named" }]),
        "a viewer finds only people already named in the column"
    );

    let (status, body) = call(&w.server, &member, Method::GET, &search, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["people"],
        json!([
            { "id": member.id.0, "name": "Alice Member" },
            { "id": named.id.0, "name": "Alice Named" }
        ]),
        "an editor keeps the full people search"
    );

    let (status, body) = call(&w.server, &stranger, Method::GET, &search, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "not_found");
}

#[tokio::test]
async fn lookup_search_finds_past_two_hundred() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let names = (1..=250).map(|number| {
        if number == 240 {
            "Product 240 needle".to_owned()
        } else {
            format!("Product {number:03}")
        }
    });
    let ids = w.seed_targets(names).await;

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/lookup/{}?q=needle", w.source, w.lookup),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["items"],
        json!([{ "id": ids[239], "shown": "Product 240 needle" }])
    );
}

#[tokio::test]
async fn lookup_search_needs_view_on_target() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let editor = w.server.user("Editor").await;
    grant(&w.server, &w.root, w.source, &editor, "editor").await;

    let (status, body) = call(
        &w.server,
        &editor,
        Method::GET,
        &format!("/api/lists/{}/lookup/{}?q=", w.source, w.lookup),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "not_found");
}

#[tokio::test]
async fn search_text_is_data() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let hostile = "%_\\'; drop table lists; -- 😀";
    let wanted = w.add_target(hostile).await;
    w.add_target("ordinary value").await;

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!(
            "/api/lists/{}/lookup/{}?q=%25_%5C%27%3B%20drop%20table%20lists%3B%20--%20%F0%9F%98%80",
            w.source, w.lookup
        ),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"], json!([{ "id": wanted, "shown": hostile }]));
}
