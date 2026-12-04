//! Rebuilding list definitions, structures, and item rows from authoritative Git refs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{Site, StoppableServer, TIMEOUT, TestUser};
use records::test_support::TestDb;
use reqwest::{Method, StatusCode};
use revisions::{Author, ItemRecord, ListChange, Stamp, TypeRef};
use serde_json::{Map, Value, json};
use uuid::Uuid;

static DATABASE_WIDE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

fn field(column: Uuid) -> Value {
    json!({
        "column": column, "required": false, "hidden": false, "default": null,
        "read_only": false, "indexed": false, "unique": false
    })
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

struct World {
    data_dir: tempfile::TempDir,
    db: TestDb,
    server: StoppableServer,
    root: TestUser,
    site: Uuid,
    list: Uuid,
    content_type: Uuid,
    title: Uuid,
}

impl World {
    async fn new() -> Self {
        let data_dir = tempfile::tempdir().unwrap();
        let db = TestDb::create().await;
        let server = StoppableServer::start(data_dir.path(), &db, |_| {});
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
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/columns",
            Some(json!({
                "id": title, "name": "Title", "description": "", "group": "General",
                "kind": { "kind": "text", "multiline": false, "max_length": 255 }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let content_type = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/types",
            Some(json!({
                "id": content_type, "name": "Record", "description": "", "parent": null,
                "fields": [field(title)], "groups": [], "changes": []
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let list = Self::create_list(&server, &root, site, content_type, "Records").await;
        Self {
            data_dir,
            db,
            server,
            root,
            site,
            list,
            content_type,
            title,
        }
    }

    async fn create_list(
        server: &Site,
        root: &TestUser,
        site: Uuid,
        content_type: Uuid,
        name: &str,
    ) -> Uuid {
        let (status, body) = call(
            server,
            root,
            Method::POST,
            &format!("/api/sites/{site}/lists"),
            Some(json!({ "name": name, "type": content_type, "description": "" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        Uuid::parse_str(body["id"].as_str().unwrap()).unwrap()
    }

    async fn add_to(&self, list: Uuid, title: &str) -> Value {
        let (status, body) = call(
            &self.server,
            &self.root,
            Method::POST,
            &format!("/api/lists/{list}/items"),
            Some(json!({ "values": { (self.title.to_string()): title }, "groups": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }

    async fn add(&self, title: &str) -> Value {
        self.add_to(self.list, title).await
    }

    fn direct_item(&self, list: Uuid, title: &str) -> ItemRecord {
        let mut values = Map::new();
        values.insert(self.title.to_string(), json!(title));
        ItemRecord {
            schema: 1,
            id: Uuid::new_v4(),
            list,
            content_type: TypeRef {
                id: self.content_type,
                version: 1,
            },
            values,
            groups: Map::new(),
            created: Stamp {
                at: "2026-12-04T12:00:00Z".into(),
                by: Author {
                    id: self.root.id.0.to_string(),
                    name: "Root".into(),
                },
            },
            modified: None,
            deleted: None,
            bin_stage: None,
            purged: None,
        }
    }

    fn write_direct(&self, item: ItemRecord) {
        let store =
            revisions::RevisionStore::open(&server::library_path(self.data_dir.path())).unwrap();
        let tip = store.list_tip(item.list).unwrap();
        let message = format!("test: write {} while stopped", item.id);
        let author = item.created.by.clone();
        store
            .write_list(&ListChange {
                author: &author,
                message: &message,
                list: item.list,
                expected_tip: tip.as_ref(),
                list_record: None,
                items: &[item],
                remove: &[],
            })
            .unwrap();
    }

    fn restart(&mut self) {
        self.server.stop();
        self.server = StoppableServer::start(self.data_dir.path(), &self.db, |_| {});
    }

    async fn page(&self, list: Uuid) -> (StatusCode, Value) {
        call(
            &self.server,
            &self.root,
            Method::GET,
            &format!("/api/lists/{list}/items?offset=0&limit=100"),
            None,
        )
        .await
    }
}

#[tokio::test]
async fn dropped_tables_are_rebuilt_from_git() {
    let _exclusive = DATABASE_WIDE.write().await;
    let mut w = World::new().await;
    let first = w.add("one").await;
    let second = w.add("two").await;
    let item = first["item"]["id"].as_str().unwrap().to_owned();
    let map = w.server.records_db().list_map(w.list).await.unwrap();
    w.server.stop();
    for group in map.groups.values().filter_map(|group| group.group_no) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "drop table {}",
            records::group_table(map.table_no, group)
        )))
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop table {}",
        records::item_table(map.table_no)
    )))
    .execute(w.db.db.test_pool())
    .await
    .unwrap();
    sqlx::query("delete from list_column_map where list_id = $1")
        .bind(w.list)
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
    sqlx::query("delete from list_group_map where list_id = $1")
        .bind(w.list)
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
    w.server = StoppableServer::start(w.data_dir.path(), &w.db, |_| {});

    let (status, page) = w.page(w.list).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 2);
    assert!(page["items"].as_array().unwrap().iter().any(|item| {
        item["id"] == second["item"]["id"]
            && item["values"][w.title.to_string()] == second["item"]["values"][w.title.to_string()]
    }));
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["item"], first["item"]);
}

#[tokio::test]
async fn rows_missing_after_a_crash_are_restored() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    w.server.stop();
    let item = w.direct_item(w.list, "written only to Git");
    let id = item.id;
    w.write_direct(item);
    w.server = StoppableServer::start(w.data_dir.path(), &w.db, |_| {});

    let (status, page) = w.page(w.list).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["id"], id.to_string());
    assert_eq!(
        page["items"][0]["values"][w.title.to_string()],
        "written only to Git"
    );
}

#[tokio::test]
async fn row_without_a_file_is_removed() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    let saved = w.add("remove me").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    w.server.stop();
    let store = revisions::RevisionStore::open(&server::library_path(w.data_dir.path())).unwrap();
    let tip = store.list_tip(w.list).unwrap();
    let author = Author {
        id: w.root.id.0.to_string(),
        name: "Root".into(),
    };
    store
        .write_list(&ListChange {
            author: &author,
            message: "test: remove item file",
            list: w.list,
            expected_tip: tip.as_ref(),
            list_record: None,
            items: &[],
            remove: &[item],
        })
        .unwrap();
    w.server = StoppableServer::start(w.data_dir.path(), &w.db, |_| {});

    let (status, page) = w.page(w.list).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 0);
    assert_eq!(
        w.server
            .records_db()
            .any_item_version(w.list, item)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn unchanged_lists_are_not_read_in_full() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    w.add("steady").await;
    w.restart();
    let report = server::lists::reconcile::reconcile(w.server.state().await)
        .await
        .unwrap();

    assert_eq!(report.compared, 0, "{report:?}");
    assert_eq!(report.rewritten, 0, "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
}

#[tokio::test]
async fn one_broken_list_does_not_stop_others() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    let good = World::create_list(&w.server, &w.root, w.site, w.content_type, "Good records").await;
    w.server.stop();
    let store = revisions::RevisionStore::open(&server::library_path(w.data_dir.path())).unwrap();
    let mut broken = store.read_list_record(w.list).unwrap().unwrap();
    broken.content_type = Uuid::new_v4();
    let tip = store.list_tip(w.list).unwrap();
    store
        .write_list(&ListChange {
            author: &broken.created.by,
            message: "test: break list type",
            list: w.list,
            expected_tip: tip.as_ref(),
            list_record: Some(&broken),
            items: &[],
            remove: &[],
        })
        .unwrap();
    let item = w.direct_item(good, "good row");
    w.write_direct(item);
    w.server = StoppableServer::start(w.data_dir.path(), &w.db, |_| {});

    let report = server::lists::reconcile::reconcile(w.server.state().await)
        .await
        .unwrap();
    assert!(report.failed.iter().any(|(list, _)| *list == w.list));
    assert!(
        w.server
            .records_db()
            .list(w.list)
            .await
            .unwrap()
            .unwrap()
            .unavailable
    );
    let (status, page) = w.page(good).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 1);
}

#[tokio::test]
async fn unavailable_list_recovers_after_repair() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    sqlx::query("alter table events rename to events_during_failure")
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(json!({ "values": { (w.title.to_string()): "recover" }, "groups": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    sqlx::query("alter table events_during_failure rename to events")
        .execute(w.db.db.test_pool())
        .await
        .unwrap();

    let page = tokio::time::timeout(TIMEOUT, async {
        loop {
            let (status, page) = w.page(w.list).await;
            if status == StatusCode::OK && page["total"] == 1 {
                break page;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("background list repair");
    assert_eq!(page["items"][0]["values"][w.title.to_string()], "recover");
    assert!(
        !w.server
            .records_db()
            .list(w.list)
            .await
            .unwrap()
            .unwrap()
            .unavailable
    );
}
