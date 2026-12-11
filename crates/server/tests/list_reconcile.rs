//! Rebuilding list definitions, structures, and item rows from authoritative Git refs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{Site, StoppableServer, TIMEOUT, TestUser};
use records::{NewEvent, item_table, test_support::TestDb};
use reqwest::{Method, StatusCode};
use revisions::{Author, FieldUse, ItemRecord, ListChange, SchemaChange, Stamp, TypeRef};
use serde_json::{Map, Value, json};
use sqlx::Executor;
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

static DATABASE_WIDE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

fn field(column: Uuid, unique: bool) -> Value {
    json!({
        "column": column, "required": false, "hidden": false, "default": null,
        "read_only": false, "indexed": false, "unique": unique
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
    lines: Uuid,
}

impl World {
    async fn new() -> Self {
        Self::with_unique_title(false).await
    }

    async fn with_unique_title(unique: bool) -> Self {
        let data_dir = tempfile::tempdir().unwrap();
        let db = TestDb::create().await;
        let server = StoppableServer::start(data_dir.path(), &db, |_| {});
        // Wait for start-up (migrations, reconciliation) without a deadline: the first request's
        // 5 s client timeout would otherwise also cover start-up, which several servers starting
        // in parallel can exceed.
        server.state().await;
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
        let lines = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/types",
            Some(json!({
                "id": content_type, "name": "Record", "description": "", "parent": null,
                "fields": [field(title, unique)], "changes": [],
                "groups": [{
                    "id": lines, "name": "Lines", "repeating": true,
                    "fields": [], "groups": []
                }]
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
            lines,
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

    async fn add_with_line(&self, title: &str) -> Value {
        let (status, body) = call(
            &self.server,
            &self.root,
            Method::POST,
            &format!("/api/lists/{}/items", self.list),
            Some(json!({
                "values": { (self.title.to_string()): title },
                "groups": { (self.lines.to_string()): [{ "values": {}, "groups": {} }] }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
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
        let id = item.id;
        let action = if revisions::RevisionStore::open(&server::library_path(self.data_dir.path()))
            .unwrap()
            .read_item(item.list, id)
            .unwrap()
            .is_some()
        {
            "change"
        } else {
            "add"
        };
        self.write_direct_with_message(item, &format!("list: {action} {id}"));
    }

    fn write_direct_with_message(&self, item: ItemRecord, message: &str) {
        let store =
            revisions::RevisionStore::open(&server::library_path(self.data_dir.path())).unwrap();
        let tip = store.list_tip(item.list).unwrap();
        let author = item.created.by.clone();
        store
            .write_list(&ListChange {
                author: &author,
                message,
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

    /// Starts the stopped server and waits until its start-up reconciliation has finished.
    ///
    /// `StoppableServer::start` returns before `prepare` runs; a test that reads PostgreSQL
    /// directly (rather than through a request, which waits for the server) must wait here, or
    /// it races the repair it is checking.
    async fn start_and_wait(&mut self) {
        self.server = StoppableServer::start(self.data_dir.path(), &self.db, |_| {});
        self.server.state().await;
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

    async fn group_rows(&self, table: &str, item: Uuid) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select count(*) from {table} where item_id = $1"
        )))
        .bind(item)
        .fetch_one(self.db.db.test_pool())
        .await
        .unwrap()
    }

    async fn row_xmin(&self, table: &str, item: Uuid) -> String {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select xmin::text from {table} where id = $1"
        )))
        .bind(item)
        .fetch_one(self.db.db.test_pool())
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn saves_do_not_wait_for_a_refill() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let mut items = Vec::with_capacity(2_000);
    for number in 0..2_000 {
        items.push(w.direct_item(w.list, &format!("Item {number}")));
    }
    let store = revisions::RevisionStore::open(&server::library_path(w.data_dir.path())).unwrap();
    let tip = store.list_tip(w.list).unwrap().unwrap();
    store
        .write_list(&ListChange {
            author: &Author {
                id: w.root.id.0.to_string(),
                name: "Root".into(),
            },
            message: "list: bulk refill fixture",
            list: w.list,
            expected_tip: Some(&tip),
            list_record: None,
            items: &items,
            remove: &[],
        })
        .unwrap();
    sqlx::query("update lists set refill_generation = structure_generation where id = $1")
        .bind(w.list)
        .execute(w.server.records_db().test_pool())
        .await
        .unwrap();
    let state = w.server.app_state().await;
    let history = server::lists::reconcile::pause_next_history_read_for_tests(w.list);
    let repairing = tokio::spawn({
        let state = state.clone();
        async move { server::lists::reconcile::repair_list(&state, w.list).await }
    });
    tokio::time::timeout(TIMEOUT, history.reached())
        .await
        .expect("the refill enters its history read");

    let saved = tokio::time::timeout(Duration::from_secs(1), w.add("Saved during refill"))
        .await
        .expect("a save must not wait for the refill's full history read");
    assert_eq!(
        saved["item"]["values"][w.title.to_string()],
        "Saved during refill"
    );
    history.release();
    tokio::time::timeout(Duration::from_secs(30), repairing)
        .await
        .expect("refill completes")
        .expect("refill task joins")
        .expect("refill succeeds");
}

#[tokio::test]
async fn a_map_read_during_structure_work_is_not_served_after_it() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let state = w.server.app_state().await;
    let before = state.list_map_for_tests(w.list).await.unwrap();
    let original = before.columns[&w.title].column_no;
    let replacement = original + 1_000;
    let list = w.list;
    let title = w.title;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (change_tx, change_rx) = tokio::sync::oneshot::channel();
    let db = w.server.records_db().clone();
    let run = tokio::spawn({
        async move {
            let pass_db = db.clone();
            db.with_list_structure_lock(list, move |_| async move {
                started_tx.send(()).unwrap();
                change_rx.await.unwrap();
                sqlx::query(
                    "update list_column_map set physical = $1 where list_id = $2 and column_id = $3",
                )
                .bind(format!("c_{replacement}"))
                .bind(list)
                .bind(title)
                .execute(pass_db.test_pool())
                .await
                .unwrap();
            })
            .await
            .unwrap();
        }
    });
    tokio::time::timeout(TIMEOUT, started_rx)
        .await
        .expect("the structure run starts")
        .unwrap();

    let during = state.list_map_for_tests(w.list).await.unwrap();
    assert_eq!(during.columns[&w.title].column_no, original);
    change_tx.send(()).unwrap();
    run.await.unwrap();

    let after = state.list_map_for_tests(w.list).await.unwrap();
    assert_eq!(after.columns[&w.title].column_no, replacement);
}

#[tokio::test]
async fn repair_rechecks_list_metadata_when_the_tip_moves() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let moved_type = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": moved_type, "name": "Moved record", "description": "", "parent": null,
            "fields": [field(w.title, false)], "changes": [], "groups": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    sqlx::query("update lists set refill_generation = structure_generation where id = $1")
        .bind(w.list)
        .execute(w.server.records_db().test_pool())
        .await
        .unwrap();
    let store = revisions::RevisionStore::open(&server::library_path(w.data_dir.path())).unwrap();
    let old_tip = store.list_tip(w.list).unwrap().unwrap();
    let mut record = store.read_list_record(w.list).unwrap().unwrap();
    record.content_type = moved_type;
    let history = server::lists::reconcile::pause_next_history_read_for_tests(w.list);
    let state = w.server.app_state().await;
    let list = w.list;
    let repairing =
        tokio::spawn(async move { server::lists::reconcile::repair_list(&state, list).await });
    tokio::time::timeout(TIMEOUT, history.reached())
        .await
        .expect("the repair enters its history read");

    store
        .write_list(&ListChange {
            author: &Author {
                id: w.root.id.0.to_string(),
                name: "Root".into(),
            },
            message: "list: change metadata during repair",
            list: w.list,
            expected_tip: Some(&old_tip),
            list_record: Some(&record),
            items: &[],
            remove: &[],
        })
        .unwrap();
    let new_tip = store.list_tip(w.list).unwrap().unwrap();
    history.release();
    repairing.await.unwrap().unwrap();

    let row = w.server.records_db().list(w.list).await.unwrap().unwrap();
    let new_tip = new_tip.to_string();
    assert_eq!(row.content_type, moved_type);
    assert_eq!(row.synced_tip.as_deref(), Some(new_tip.as_str()));
}

#[tokio::test]
async fn purging_a_list_drops_its_cache_entries() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let state = w.server.app_state().await;
    assert_eq!(w.page(w.list).await.0, StatusCode::OK);
    assert_eq!(
        call(
            &w.server,
            &w.root,
            Method::GET,
            &format!("/api/lists/{}/views", w.list),
            None,
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        state.list_cache_entries_for_tests(w.list).await,
        (true, true)
    );

    assert_eq!(
        call(
            &w.server,
            &w.root,
            Method::DELETE,
            &format!("/api/nodes/{}", w.list),
            None,
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    for _ in 0..2 {
        assert_eq!(
            call(
                &w.server,
                &w.root,
                Method::DELETE,
                &format!("/api/bin/{}", w.list),
                None,
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
    }

    assert_eq!(
        state.list_cache_entries_for_tests(w.list).await,
        (false, false)
    );
}

#[tokio::test]
async fn link_revocation_is_not_held_up_by_structure_work() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let (status, settings) = call(
        &w.server,
        &w.root,
        Method::PUT,
        "/api/settings/sharing",
        Some(json!({ "anyone_links": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    let expires = OffsetDateTime::now_utc() + time::Duration::hours(1);
    let (status, made) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/nodes/{}/links", w.list),
        Some(json!({
            "kind": "anyone",
            "role": "viewer",
            "expires_at": expires.format(&Rfc3339).unwrap()
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let token = made["url"].as_str().unwrap().rsplit('/').next().unwrap();
    let before = reqwest::get(w.server.url(&format!("/api/l/{token}")))
        .await
        .unwrap();
    assert_eq!(before.status(), StatusCode::OK);

    let added = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": added, "name": "Blocked column", "description": "", "group": "General",
            "kind": { "kind": "text", "multiline": false, "max_length": 255 }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let map = w.server.records_db().list_map(w.list).await.unwrap();
    let mut held = w.server.records_db().test_pool().acquire().await.unwrap();
    held.execute("begin").await.unwrap();
    held.execute(sqlx::AssertSqlSafe(format!(
        "lock table {} in access share mode",
        item_table(map.table_no)
    )))
    .await
    .unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1,
            "fields": [field(w.title, false), field(added, false)],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [], "groups": []
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    tokio::time::timeout(
        Duration::from_secs(1),
        server::sweep_once(
            w.server.state().await,
            OffsetDateTime::now_utc() + time::Duration::hours(2),
        ),
    )
    .await
    .expect("link sweep must not run pending list structure work");
    let after = reqwest::get(w.server.url(&format!("/api/l/{token}")))
        .await
        .unwrap();
    assert_eq!(after.status(), StatusCode::NOT_FOUND);
    held.execute("rollback").await.unwrap();
}

fn corrupt_type_record(data_dir: &std::path::Path, content_type: Uuid) {
    let repo = gix::open(server::library_path(data_dir)).unwrap();
    let tip = repo
        .find_reference(revisions::SCHEMA_REF)
        .unwrap()
        .id()
        .detach();
    let commit = repo.find_commit(tip).unwrap();
    let corrupt = repo.write_blob(b"not json\n").unwrap().detach();
    let shard = content_type
        .simple()
        .to_string()
        .chars()
        .take(2)
        .collect::<String>();
    let mut editor = repo.edit_tree(commit.tree_id().unwrap()).unwrap();
    editor
        .upsert(
            format!("types/{shard}/{content_type}.json"),
            gix::object::tree::EntryKind::Blob,
            corrupt,
        )
        .unwrap();
    let tree = editor.write().unwrap().detach();
    let signature = gix::actor::Signature {
        name: "Root".into(),
        email: "root@sharecraft.invalid".into(),
        time: gix::date::Time::now_utc(),
    };
    let broken = repo
        .write_object(&gix::objs::Commit {
            tree,
            parents: [tip].into_iter().collect(),
            author: signature.clone(),
            committer: signature,
            encoding: None,
            message: "test: corrupt content type\n".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();
    repo.reference(
        revisions::SCHEMA_REF,
        broken,
        gix::refs::transaction::PreviousValue::Any,
        "test",
    )
    .unwrap();
}

fn remove_type_record(data_dir: &std::path::Path, content_type: Uuid) {
    let store = revisions::RevisionStore::open(&server::library_path(data_dir)).unwrap();
    let tip = store.schema_tip().unwrap().unwrap();
    store
        .write_schema(&SchemaChange {
            author: &Author {
                id: "test".into(),
                name: "Test".into(),
            },
            message: "test: remove content type",
            expected_tip: Some(&tip),
            columns: &[],
            types: &[],
            removed_columns: &[],
            removed_types: &[content_type],
        })
        .unwrap();
}

#[tokio::test]
async fn definition_gone_from_git_is_pruned() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    let unused = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": unused, "name": "Unused record", "description": "", "parent": null,
            "fields": [field(w.title, false)], "changes": [], "groups": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    w.server.stop();
    remove_type_record(w.data_dir.path(), unused);

    w.start_and_wait().await;

    assert_eq!(
        w.server.records_db().content_type(unused).await.unwrap(),
        None
    );
    let (_, broken_types) = w
        .server
        .records_db()
        .schema_reconcile_failures()
        .await
        .unwrap();
    assert!(!broken_types.contains(&unused));
}

#[tokio::test]
async fn definition_in_use_gone_from_git_is_broken() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    w.server.stop();
    remove_type_record(w.data_dir.path(), w.content_type);

    w.start_and_wait().await;

    assert!(
        w.server
            .records_db()
            .content_type(w.content_type)
            .await
            .unwrap()
            .is_some()
    );
    let (_, broken_types) = w
        .server
        .records_db()
        .schema_reconcile_failures()
        .await
        .unwrap();
    assert!(broken_types.contains(&w.content_type));
    let (status, body) = w.page(w.list).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "type_broken");
}

fn read_type_record(data_dir: &std::path::Path, content_type: Uuid) -> revisions::TypeRecord {
    let store = revisions::RevisionStore::open(&server::library_path(data_dir)).unwrap();
    store
        .read_schema()
        .unwrap()
        .1
        .into_iter()
        .find(|record| record.id == content_type)
        .unwrap()
}

fn put_type_record(data_dir: &std::path::Path, record: revisions::TypeRecord) {
    let store = revisions::RevisionStore::open(&server::library_path(data_dir)).unwrap();
    let tip = store.schema_tip().unwrap().unwrap();
    store
        .write_schema(&SchemaChange {
            author: &Author {
                id: "test".into(),
                name: "Test".into(),
            },
            message: "test: restore content type",
            expected_tip: Some(&tip),
            columns: &[],
            types: &[record],
            removed_columns: &[],
            removed_types: &[],
        })
        .unwrap();
}

#[tokio::test]
async fn broken_mark_clears_when_the_file_comes_back() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    w.add("kept").await;
    w.server.stop();
    let record = read_type_record(w.data_dir.path(), w.content_type);
    remove_type_record(w.data_dir.path(), w.content_type);
    w.start_and_wait().await;
    let (_, broken_types) = w
        .server
        .records_db()
        .schema_reconcile_failures()
        .await
        .unwrap();
    assert!(broken_types.contains(&w.content_type));
    w.server.stop();

    put_type_record(w.data_dir.path(), record);
    w.start_and_wait().await;

    let (_, broken_types) = w
        .server
        .records_db()
        .schema_reconcile_failures()
        .await
        .unwrap();
    assert!(!broken_types.contains(&w.content_type));
    let (status, body) = w.page(w.list).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("kept"), "{body}");
}

#[tokio::test]
async fn broken_definition_no_longer_used_is_pruned_at_an_unchanged_tip() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    w.server.stop();
    remove_type_record(w.data_dir.path(), w.content_type);
    w.start_and_wait().await;
    let (_, broken_types) = w
        .server
        .records_db()
        .schema_reconcile_failures()
        .await
        .unwrap();
    assert!(broken_types.contains(&w.content_type));
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::DELETE,
        &format!("/api/nodes/{}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    for _ in 0..2 {
        let (status, body) = call(
            &w.server,
            &w.root,
            Method::DELETE,
            &format!("/api/bin/{}", w.list),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    let list_exists: bool = sqlx::query_scalar("select exists (select 1 from lists where id = $1)")
        .bind(w.list)
        .fetch_one(w.db.db.test_pool())
        .await
        .unwrap();
    assert!(!list_exists);
    w.server.stop();

    // The schema tip has not moved since the last start-up.
    w.start_and_wait().await;

    assert_eq!(
        w.server
            .records_db()
            .content_type(w.content_type)
            .await
            .unwrap(),
        None
    );
    let (_, broken_types) = w
        .server
        .records_db()
        .schema_reconcile_failures()
        .await
        .unwrap();
    assert!(!broken_types.contains(&w.content_type));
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
    w.start_and_wait().await;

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
    w.start_and_wait().await;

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
    w.start_and_wait().await;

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
    w.start_and_wait().await;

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
async fn broken_type_fails_only_its_lists() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Broken record").await;
    let item = saved["item"]["id"].as_str().unwrap();
    let item_version = saved["version"].as_str().unwrap();
    let stage_one = w.add("Stage one").await;
    let stage_one_id = stage_one["item"]["id"].as_str().unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::DELETE,
        &format!(
            "/api/lists/{}/items/{stage_one_id}?version={}",
            w.list,
            stage_one["version"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let stage_two = w.add("Stage two").await;
    let stage_two_id = stage_two["item"]["id"].as_str().unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::DELETE,
        &format!(
            "/api/lists/{}/items/{stage_two_id}?version={}",
            w.list,
            stage_two["version"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{stage_two_id}/second-stage", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let healthy_column = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": healthy_column, "name": "Healthy title", "description": "", "group": "General",
            "kind": { "kind": "text", "multiline": false, "max_length": 255 }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let healthy_type = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": healthy_type, "name": "Healthy record", "description": "", "parent": null,
            "fields": [field(healthy_column, false)], "changes": [], "groups": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let healthy =
        World::create_list(&w.server, &w.root, w.site, healthy_type, "Healthy records").await;
    let child_type = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": child_type, "name": "Child record", "description": "",
            "parent": w.content_type, "fields": [], "groups": [],
            "changes": [{
                "change": "add_group",
                "under": null,
                "group": {
                    "id": Uuid::new_v4(),
                    "name": "Child details",
                    "repeating": false,
                    "fields": [],
                    "groups": []
                }
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let child = World::create_list(&w.server, &w.root, w.site, child_type, "Child records").await;
    sqlx::query("update schema_sync set broken_types = array[$1]::uuid[] where only_row")
        .bind(w.content_type)
        .execute(w.db.db.test_pool())
        .await
        .unwrap();

    let routes = [
        (Method::GET, format!("/api/lists/{}", w.list), None),
        (Method::GET, format!("/api/lists/{}/items", w.list), None),
        (
            Method::POST,
            format!("/api/lists/{}/query", w.list),
            Some(json!({})),
        ),
        (
            Method::GET,
            format!("/api/lists/{}/items/{item}", w.list),
            None,
        ),
        (Method::GET, format!("/api/lists/{}/views", w.list), None),
        (
            Method::GET,
            format!("/api/lists/{}/bin?stage=1", w.list),
            None,
        ),
        (
            Method::GET,
            format!("/api/lists/{}/people?column={}&q=", w.list, w.title),
            None,
        ),
        (
            Method::GET,
            format!("/api/lists/{}/lookup/{}?q=", w.list, w.title),
            None,
        ),
        (
            Method::GET,
            format!("/api/lists/{}/items/{item}/history", w.list),
            None,
        ),
        (
            Method::DELETE,
            format!("/api/lists/{}/items/{item}?version={item_version}", w.list),
            None,
        ),
        (
            Method::POST,
            format!("/api/lists/{}/bin/{stage_one_id}/restore", w.list),
            None,
        ),
        (
            Method::POST,
            format!("/api/lists/{}/bin/{stage_one_id}/second-stage", w.list),
            None,
        ),
        (
            Method::POST,
            format!("/api/lists/{}/bin/{stage_two_id}/purge", w.list),
            None,
        ),
    ];
    for (method, path, body) in routes {
        let (status, broken) = call(&w.server, &w.root, method, &path, body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {broken}");
        assert_eq!(broken["error"], "type_broken", "{path}: {broken}");
    }
    let (status, page) = w.page(healthy).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let (status, ancestor) = w.page(child).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{ancestor}");
    assert_eq!(ancestor["error"], "type_broken");

    sqlx::query(
        "update schema_sync set broken_types = '{}'::uuid[], broken_columns = array[$1]::uuid[] \
         where only_row",
    )
    .bind(w.title)
    .execute(w.db.db.test_pool())
    .await
    .unwrap();
    let (status, broken_column) = w.page(w.list).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{broken_column}");
    assert_eq!(broken_column["error"], "type_broken");
    let (status, page) = w.page(healthy).await;
    assert_eq!(status, StatusCode::OK, "{page}");
}

#[tokio::test]
async fn missing_table_marks_unavailable_but_a_race_does_not() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let missing =
        World::create_list(&w.server, &w.root, w.site, w.content_type, "Missing table").await;
    let racing =
        World::create_list(&w.server, &w.root, w.site, w.content_type, "Racing table").await;

    let missing_map = w.server.records_db().list_map(missing).await.unwrap();
    let missing_group_table = records::group_table(
        missing_map.table_no,
        missing_map.groups[&w.lines].group_no.unwrap(),
    );
    let gate_id = Uuid::new_v4();
    let suffix = gate_id.simple().to_string();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop table {missing_group_table}"
    )))
    .execute(w.db.db.test_pool())
    .await
    .unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{missing}/items"),
        Some(json!({
            "values": { (w.title.to_string()): "Missing" },
            "groups": { (w.lines.to_string()): [{ "values": {}, "groups": {} }] }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "unavailable");
    assert!(
        w.server
            .records_db()
            .list(missing)
            .await
            .unwrap()
            .unwrap()
            .unavailable
    );

    let racing_map = w.server.records_db().list_map(racing).await.unwrap();
    let racing_item_table = records::item_table(racing_map.table_no);
    let function = format!("task10_race_{suffix}");
    let trigger = format!("task10_race_trigger_{suffix}");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create function {function}() returns trigger language plpgsql as $$ \
         begin raise exception 'simulated relation race' using errcode = '42P01'; end $$"
    )))
    .execute(w.db.db.test_pool())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create trigger {trigger} before insert on {racing_item_table} \
         for each row execute function {function}()"
    )))
    .execute(w.db.db.test_pool())
    .await
    .unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{racing}/items"),
        Some(json!({
            "values": { (w.title.to_string()): "Racing" }, "groups": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "structure_pending");
    assert!(
        !w.server
            .records_db()
            .list(racing)
            .await
            .unwrap()
            .unwrap()
            .unavailable
    );
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop trigger {trigger} on {racing_item_table}"
    )))
    .execute(w.db.db.test_pool())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("drop function {function}()")))
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn missing_type_is_retried_without_reading_list_items() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    // `lists.content_type` references `content_types`, so a list cannot point at an absent type
    // row. A type is missing for repair when the schema step recorded its Git record as broken
    // (N2): repair leaves recorded broken types out before resolving, exactly as for a type
    // whose file cannot be read.
    sqlx::query("update schema_sync set broken_types = array[$1]::uuid[] where only_row")
        .bind(w.content_type)
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
    sqlx::query("update lists set unavailable = true where id = $1")
        .bind(w.list)
        .execute(w.db.db.test_pool())
        .await
        .unwrap();

    let report = server::lists::reconcile::reconcile(w.server.state().await)
        .await
        .unwrap();

    assert_eq!(report.compared, 0, "{report:?}");
    assert_eq!(report.rewritten, 0, "{report:?}");
    assert!(report.failed.iter().any(|(list, _)| *list == w.list));
}

#[tokio::test]
async fn query_refuses_a_list_marked_unavailable() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    w.add("Stale").await;
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/query", w.list),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query("update lists set unavailable = true where id = $1")
        .bind(w.list)
        .execute(w.db.db.test_pool())
        .await
        .unwrap();

    for (method, path, body) in [
        (Method::GET, format!("/api/lists/{}/items", w.list), None),
        (
            Method::POST,
            format!("/api/lists/{}/query", w.list),
            Some(json!({})),
        ),
    ] {
        let (status, refused) = call(&w.server, &w.root, method, &path, body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {refused}");
        assert_eq!(refused["error"], "unavailable", "{path}: {refused}");
    }
}

#[tokio::test]
async fn unchanged_broken_schema_tip_skips_definition_work_and_full_compare() {
    let _exclusive = DATABASE_WIDE.write().await;
    let mut w = World::new().await;
    w.server.stop();
    corrupt_type_record(w.data_dir.path(), w.content_type);
    w.start_and_wait().await;

    let report = server::lists::reconcile::reconcile(w.server.state().await)
        .await
        .unwrap();

    assert_eq!(report.definitions, 0, "{report:?}");
    assert_eq!(report.compared, 0, "{report:?}");
    assert_eq!(report.rewritten, 0, "{report:?}");
    assert!(report.failed.iter().any(|(list, _)| *list == w.list));
}

#[tokio::test]
async fn unavailable_list_recovers_after_repair() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let map = w.server.records_db().list_map(w.list).await.unwrap();
    let table = records::item_table(map.table_no);
    // A trigger refuses every insert into and delete from the item table with an error the
    // mirror write does not classify as a refusal, so the save's mirror write fails after its Git
    // commit (marking the list unavailable and starting the immediate repair). A repair always
    // starts its row rewrite with a delete, which the trigger counts before refusing it: the
    // count proves a repair ran and failed, without relying on any event being written.
    for statement in [
        "create sequence list_repair_attempts".to_owned(),
        "create function refuse_list_rows() returns trigger language plpgsql as $$ \
         begin \
             if tg_op = 'DELETE' then perform nextval('list_repair_attempts'); end if; \
             raise exception 'list rows refused by the test'; \
         end $$"
            .to_owned(),
        format!(
            "create trigger refuse_list_rows before insert or delete on {table} \
             for each statement execute function refuse_list_rows()"
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(w.db.db.test_pool())
            .await
            .unwrap();
    }
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(json!({ "values": { (w.title.to_string()): "recover" }, "groups": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let repair_tried: bool =
                sqlx::query_scalar("select is_called from list_repair_attempts")
                    .fetch_one(w.db.db.test_pool())
                    .await
                    .unwrap();
            let unavailable = w
                .server
                .records_db()
                .list(w.list)
                .await
                .unwrap()
                .unwrap()
                .unavailable;
            if repair_tried && unavailable {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the immediate repair must run and fail while the item table refuses rows");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop trigger refuse_list_rows on {table}"
    )))
    .execute(w.db.db.test_pool())
    .await
    .unwrap();
    // The immediate repair has given up; only the pending-structure sweep's retry of unavailable
    // lists can bring the row back now.
    server::sweep_once(w.server.state().await, OffsetDateTime::now_utc()).await;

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

#[tokio::test]
async fn incremental_repair_rewrites_only_changed_items() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    let changed = w.add("before").await;
    let steady = w.add("steady").await;
    let changed_id = Uuid::parse_str(changed["item"]["id"].as_str().unwrap()).unwrap();
    let steady_id = Uuid::parse_str(steady["item"]["id"].as_str().unwrap()).unwrap();
    let map = w.server.records_db().list_map(w.list).await.unwrap();
    let table = records::item_table(map.table_no);
    let steady_before = w.row_xmin(&table, steady_id).await;
    w.server.stop();
    let store = revisions::RevisionStore::open(&server::library_path(w.data_dir.path())).unwrap();
    let mut record = store.read_item(w.list, changed_id).unwrap().unwrap();
    record
        .values
        .insert(w.title.to_string(), Value::String("after".into()));
    w.write_direct(record);
    w.start_and_wait().await;

    let steady_after = w.row_xmin(&table, steady_id).await;
    let (status, page) = w.page(w.list).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        steady_after, steady_before,
        "the unchanged row was rewritten"
    );
    assert!(page["items"].as_array().unwrap().iter().any(|item| {
        item["id"] == changed_id.to_string() && item["values"][w.title.to_string()] == "after"
    }));
}

#[tokio::test]
async fn repair_after_take_back_keeps_the_clients_accepted_version() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::with_unique_title(true).await;
    w.add("taken").await;
    let held = w.add("held").await;
    let item = Uuid::parse_str(held["item"]["id"].as_str().unwrap()).unwrap();
    let (status, refused) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "version": held["version"],
            "values": { (w.title.to_string()): "taken" },
            "groups": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    w.server.stop();
    sqlx::query("update lists set synced_tip = null where id = $1")
        .bind(w.list)
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
    w.start_and_wait().await;

    assert_eq!(
        w.server
            .records_db()
            .any_item_version(w.list, item)
            .await
            .unwrap(),
        Some(held["version"].as_str().unwrap().to_owned())
    );
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "version": held["version"],
            "values": { (w.title.to_string()): "free" },
            "groups": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn repair_allows_two_unique_values_to_swap() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::with_unique_title(true).await;
    let first = w.add("A").await;
    let second = w.add("B").await;
    let first_id = Uuid::parse_str(first["item"]["id"].as_str().unwrap()).unwrap();
    let second_id = Uuid::parse_str(second["item"]["id"].as_str().unwrap()).unwrap();
    w.server.stop();
    let store = revisions::RevisionStore::open(&server::library_path(w.data_dir.path())).unwrap();
    let mut first_record = store.read_item(w.list, first_id).unwrap().unwrap();
    let mut second_record = store.read_item(w.list, second_id).unwrap().unwrap();
    first_record
        .values
        .insert(w.title.to_string(), Value::String("B".into()));
    second_record
        .values
        .insert(w.title.to_string(), Value::String("A".into()));
    let tip = store.list_tip(w.list).unwrap();
    let author = first_record.created.by.clone();
    store
        .write_list(&ListChange {
            author: &author,
            message: "test: swap unique values",
            list: w.list,
            expected_tip: tip.as_ref(),
            list_record: None,
            items: &[first_record, second_record],
            remove: &[],
        })
        .unwrap();
    w.start_and_wait().await;

    let (status, page) = w.page(w.list).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page["items"].as_array().unwrap().iter().any(|item| {
        item["id"] == first_id.to_string() && item["values"][w.title.to_string()] == "B"
    }));
    assert!(page["items"].as_array().unwrap().iter().any(|item| {
        item["id"] == second_id.to_string() && item["values"][w.title.to_string()] == "A"
    }));
}

#[tokio::test]
async fn dropping_only_a_group_table_rebuilds_it() {
    let _exclusive = DATABASE_WIDE.write().await;
    let mut w = World::new().await;
    let saved = w.add_with_line("has a line").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let map = w.server.records_db().list_map(w.list).await.unwrap();
    let group_no = map.groups[&w.lines].group_no.unwrap();
    let group_table = records::group_table(map.table_no, group_no);
    w.server.stop();
    sqlx::query(sqlx::AssertSqlSafe(format!("drop table {group_table}")))
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
    w.start_and_wait().await;

    // Group numbers are allocated, never reused: the rebuilt table gets a fresh number, and the
    // list's mapping must name a table that exists.
    let rebuilt = w.server.records_db().list_map(w.list).await.unwrap();
    let rebuilt_no = rebuilt.groups[&w.lines]
        .group_no
        .expect("the group is mapped to a table again");
    let rebuilt_table = records::group_table(rebuilt.table_no, rebuilt_no);
    for (table, wanted) in [
        (&group_table, rebuilt_table == group_table),
        (&rebuilt_table, true),
    ] {
        let exists: bool = sqlx::query_scalar("select to_regclass($1) is not null")
            .bind(table)
            .fetch_one(w.db.db.test_pool())
            .await
            .unwrap();
        assert_eq!(exists, wanted, "{table}");
    }
    assert!(!rebuilt.structure_pending);
    let (status, page) = w.page(w.list).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == item.to_string()),
        "{page}"
    );
    // A page carries item columns only (its `groups` is always empty), so the rebuilt lines are
    // checked where they live: the item's entry must be back in the rebuilt group table.
    assert_eq!(w.group_rows(&rebuilt_table, item).await, 1);
}

#[tokio::test]
async fn missing_item_table_save_is_taken_back_and_worker_repairs_the_list() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let saved = w.add_with_line("survives").await;
    let saved_id = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let map = w.server.records_db().list_map(w.list).await.unwrap();
    let table = records::item_table(map.table_no);
    sqlx::query(sqlx::AssertSqlSafe(format!("drop table {table} cascade")))
        .execute(w.db.db.test_pool())
        .await
        .unwrap();

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(json!({ "values": { (w.title.to_string()): "refused" }, "groups": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        w.server
            .records_db()
            .list(w.list)
            .await
            .unwrap()
            .unwrap()
            .unavailable
    );

    let page = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (status, page) = w.page(w.list).await;
            if status == StatusCode::OK {
                break page;
            }
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{page}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the list worker repairs the missing item table");
    assert!(
        page["items"].as_array().unwrap().iter().any(|item| {
            item["id"] == saved_id.to_string() && item["values"][w.title.to_string()] == "survives"
        }),
        "{page}"
    );
    // Pages carry item columns only; the item's line must be back in its group table.
    let repaired = w.server.records_db().list_map(w.list).await.unwrap();
    let lines_table = records::group_table(
        repaired.table_no,
        repaired.groups[&w.lines].group_no.unwrap(),
    );
    assert_eq!(w.group_rows(&lines_table, saved_id).await, 1);
    let fks: i64 = sqlx::query_scalar(
        "select count(*) from pg_constraint where contype = 'f' and conrelid = to_regclass($1)",
    )
    .bind(&lines_table)
    .fetch_one(w.db.db.test_pool())
    .await
    .unwrap();
    let old_table = records::group_table(map.table_no, map.groups[&w.lines].group_no.unwrap());
    let old_exists: bool = sqlx::query_scalar("select to_regclass($1) is not null")
        .bind(&old_table)
        .fetch_one(w.db.db.test_pool())
        .await
        .unwrap();
    // The stale group table (whose key to the dropped item table went with it) is replaced by
    // one that references the rebuilt item table again.
    assert!(
        old_table == lines_table || !old_exists,
        "{old_table} left behind"
    );
    assert_eq!(
        fks, 1,
        "{lines_table} must reference the rebuilt item table"
    );
    let saved_again = w.add_with_line("works again").await;
    assert_eq!(
        saved_again["item"]["values"][w.title.to_string()],
        "works again"
    );
}

#[tokio::test]
async fn deleted_bin_row_keeps_its_action_metadata_after_full_repair() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    let saved = w.add("in the bin").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::DELETE,
        &format!(
            "/api/lists/{}/items/{item}?version={}",
            w.list,
            saved["version"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let map = w.server.records_db().list_map(w.list).await.unwrap();
    let table = records::item_table(map.table_no);
    let before: (OffsetDateTime, i16, OffsetDateTime, Uuid) =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select deleted_at, bin_stage, modified_at, modified_by from {table} where id = $1"
        )))
        .bind(item)
        .fetch_one(w.db.db.test_pool())
        .await
        .unwrap();
    w.server.stop();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "delete from {table} where id = $1"
    )))
    .bind(item)
    .execute(w.db.db.test_pool())
    .await
    .unwrap();
    sqlx::query("update lists set synced_tip = null where id = $1")
        .bind(w.list)
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
    w.start_and_wait().await;

    let after: (OffsetDateTime, i16, OffsetDateTime, Uuid) =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select deleted_at, bin_stage, modified_at, modified_by from {table} where id = $1"
        )))
        .bind(item)
        .fetch_one(w.db.db.test_pool())
        .await
        .unwrap();
    assert_eq!(after, before);
}

#[tokio::test]
async fn purged_tombstone_has_no_row_after_full_repair() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    let saved = w.add("purge me").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        call(
            &w.server,
            &w.root,
            Method::DELETE,
            &format!(
                "/api/lists/{}/items/{item}?version={}",
                w.list,
                saved["version"].as_str().unwrap()
            ),
            None,
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &w.server,
            &w.root,
            Method::POST,
            &format!("/api/lists/{}/bin/{item}/second-stage", w.list),
            None,
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &w.server,
            &w.root,
            Method::POST,
            &format!("/api/lists/{}/bin/{item}/purge", w.list),
            None,
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    w.server.stop();
    sqlx::query("update lists set synced_tip = null where id = $1")
        .bind(w.list)
        .execute(w.db.db.test_pool())
        .await
        .unwrap();
    w.start_and_wait().await;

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
async fn removed_column_value_stays_in_git_but_not_in_repaired_row() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    let removed = Uuid::new_v4();
    w.server.stop();
    let mut item = w.direct_item(w.list, "visible");
    let id = item.id;
    item.values
        .insert(removed.to_string(), Value::String("Git only".into()));
    w.write_direct(item);
    w.start_and_wait().await;

    let (status, page) = w.page(w.list).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        page["items"][0]["values"]
            .get(removed.to_string())
            .is_none()
    );
    let store = revisions::RevisionStore::open(&server::library_path(w.data_dir.path())).unwrap();
    assert_eq!(
        store.read_item(w.list, id).unwrap().unwrap().values[&removed.to_string()],
        "Git only"
    );
}

#[tokio::test]
async fn field_added_back_is_refilled_from_git() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    w.add("Kept in Git").await;
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({ "version": 1, "fields": [], "groups": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({ "version": 2, "fields": [field(w.title, false)], "groups": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let page = tokio::time::timeout(TIMEOUT, async {
        loop {
            let (status, page) = w.page(w.list).await;
            if status == StatusCode::OK
                && page["items"][0]["values"][w.title.to_string()] == "Kept in Git"
            {
                break page;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the added column is repaired from Git");
    assert_eq!(
        page["items"][0]["values"][w.title.to_string()],
        "Kept in Git"
    );
}

#[tokio::test]
async fn save_right_after_field_is_added_stays_available() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let extra = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": extra, "name": "Extra", "description": "", "group": "General",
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
            "fields": [field(w.title, false), field(extra, false)],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [], "groups": []
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items", w.list),
        Some(json!({
            "values": {
                (w.title.to_string()): "Saved now",
                (extra.to_string()): "Present"
            },
            "groups": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["item"]["values"][extra.to_string()], "Present");
}

#[tokio::test]
async fn interrupted_type_application_is_completed_after_restart() {
    let _shared = DATABASE_WIDE.read().await;
    let mut w = World::new().await;
    let second =
        World::create_list(&w.server, &w.root, w.site, w.content_type, "Other records").await;
    let extra = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": extra, "name": "Extra", "description": "", "group": "General",
            "kind": { "kind": "text", "multiline": false, "max_length": 255 }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mut changed =
        w.db.db
            .types(Some(w.site))
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.record.id == w.content_type)
            .unwrap()
            .record;
    changed.version = 2;
    changed.fields.push(FieldUse {
        column: extra,
        required: false,
        hidden: false,
        default: None,
        read_only: false,
        indexed: false,
        unique: false,
    });
    changed.changed = Some(Stamp {
        at: "2026-12-04T12:00:00Z".into(),
        by: Author {
            id: w.root.id.0.to_string(),
            name: "Root".into(),
        },
    });
    let store = revisions::RevisionStore::open(&server::library_path(w.data_dir.path())).unwrap();
    let expected_tip = store.schema_tip().unwrap();
    let revision = store
        .write_schema(&SchemaChange {
            author: &changed.changed.as_ref().unwrap().by,
            message: "Change content type Record",
            expected_tip: expected_tip.as_ref(),
            columns: &[],
            types: std::slice::from_ref(&changed),
            removed_columns: &[],
            removed_types: &[],
        })
        .unwrap();
    drop(store);
    w.db.db
        .apply_schema_change(
            &[],
            std::slice::from_ref(&changed),
            w.root.id,
            &changed.level,
            NewEvent {
                kind: "content_type.changed",
                actor: Some(w.root.id),
                subject: None,
                document: None,
                node: None,
                detail: json!({ "id": changed.id, "version": changed.version }),
            },
            &revision.to_string(),
        )
        .await
        .unwrap();

    assert!(
        server::lists::tables::apply_structure(w.server.state().await, w.list)
            .await
            .unwrap()
    );
    let pending: bool = sqlx::query_scalar("select structure_pending from lists where id = $1")
        .bind(second)
        .fetch_one(w.db.db.test_pool())
        .await
        .unwrap();
    assert!(pending);
    w.server.stop();
    w.start_and_wait().await;

    for list in [w.list, second] {
        let (status, saved) = call(
            &w.server,
            &w.root,
            Method::POST,
            &format!("/api/lists/{list}/items"),
            Some(json!({
                "values": {
                    (w.title.to_string()): "After restart",
                    (extra.to_string()): "New field"
                },
                "groups": {}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        assert_eq!(saved["item"]["values"][extra.to_string()], "New field");
    }
}

#[tokio::test]
async fn relaxing_unique_drops_the_generated_index() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::with_unique_title(true).await;
    w.add("Duplicate").await;
    let map = w.server.records_db().list_map(w.list).await.unwrap();
    let column = &map.columns[&w.title];
    let plain = format!("lt_{}_c_{}_ix", map.table_no, column.column_no);
    let unique = format!("lt_{}_c_{}_ux", map.table_no, column.column_no);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create index {plain} on lt_{} (c_{})",
        map.table_no, column.column_no
    )))
    .execute(w.db.db.test_pool())
    .await
    .unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1,
            "fields": [field(w.title, false)],
            "groups": [{
                "id": w.lines, "name": "Lines", "repeating": true,
                "fields": [], "groups": []
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for index in [&plain, &unique] {
        let present: Option<String> = sqlx::query_scalar("select to_regclass($1)::text")
            .bind(index)
            .fetch_one(w.db.db.test_pool())
            .await
            .unwrap();
        assert_eq!(present, None, "{index} survived the structure run");
    }

    let duplicate = w.add("Duplicate").await;
    assert_eq!(
        duplicate["item"]["values"][w.title.to_string()],
        "Duplicate"
    );
}
