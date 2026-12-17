//! The change counter DriveCraft sync reads: every change to an item of a document library,
//! made through the ordinary routes, leaves a numbered row in `node_changes`, and the sweeper
//! drops what no reader needs and raises the library's floor.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::{DocId, NodeId};
use common::{FileClient, TestServer, TestUser, spawn_server};
use records::ChangeKind;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

/// A server with a site made by the administrator Root, and its library.
struct World {
    server: TestServer,
    root: TestUser,
    site: String,
    library: String,
}

async fn world() -> World {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let w = World {
        server,
        root,
        site: String::new(),
        library: String::new(),
    };
    let (status, site) = w
        .call(Method::POST, "/api/sites", Some(json!({ "name": "Team" })))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let site = site["id"].as_str().unwrap().to_owned();
    let (_, page) = w
        .call(Method::GET, &format!("/api/nodes/{site}/children"), None)
        .await;
    let library = page["items"][0]["id"].as_str().unwrap().to_owned();
    World { site, library, ..w }
}

impl World {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = self
            .server
            .http(Some(&self.root))
            .request(method, self.server.url(path));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let bytes = response.bytes().await.unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, body)
    }

    async fn folder(&self, parent: &str, name: &str) -> String {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/api/nodes/{parent}/children"),
                Some(json!({ "kind": "folder", "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_owned()
    }

    /// A GridCraft file named `name` in `parent`.
    async fn file(&self, parent: &str, name: &str) -> String {
        let (status, body) = self
            .call(
                Method::POST,
                "/api/docs",
                Some(json!({ "parent": parent, "name": name, "editor": "gridcraft" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_owned()
    }

    async fn library_two(&self) -> String {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/api/sites/{}/libraries", self.site),
                Some(json!({ "name": "Second", "kind": "document" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_owned()
    }

    /// Every row of `library`, oldest first: change number, node, what.
    async fn rows(&self, library: &str) -> Vec<(i64, String, String)> {
        let library: Uuid = library.parse().unwrap();
        let rows: Vec<(i64, Uuid, String)> = sqlx::query_as(
            "select seq, node_id, what from node_changes where library_id = $1 order by seq",
        )
        .bind(library)
        .fetch_all(self.server.records_db().test_pool())
        .await
        .unwrap();
        rows.into_iter()
            .map(|(seq, node, what)| (seq, node.to_string(), what))
            .collect()
    }

    /// The rows of `library` after the first `seen` of them.
    async fn rows_after(&self, library: &str, seen: usize) -> Vec<(i64, String, String)> {
        self.rows(library).await.split_off(seen)
    }
}

fn node(id: &str) -> NodeId {
    NodeId(id.parse().unwrap())
}

#[tokio::test]
async fn create_rename_move_delete_revise_are_recorded() {
    let w = world().await;
    let mut seen = w.rows(&w.library).await.len();
    let mut last_seq = 0;

    // Each step: the action, the item, and the kind of the one new row.
    let a = w.folder(&w.library, "A").await;
    let rows = w.rows_after(&w.library, seen).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str()),
        (a.as_str(), "created")
    );
    seen += 1;
    last_seq = last_seq.max(rows[0].0);

    let b = w.folder(&w.library, "B").await;
    let file = w.file(&a, "sheet.xlsx").await;
    let rows = w.rows_after(&w.library, seen).await;
    let made: Vec<_> = rows.iter().map(|r| (r.1.as_str(), r.2.as_str())).collect();
    assert_eq!(
        made,
        vec![(b.as_str(), "created"), (file.as_str(), "created")]
    );
    seen += 2;
    assert!(rows[0].0 > last_seq && rows[1].0 > rows[0].0);
    last_seq = rows[1].0;

    let steps = [
        ("rename", json!({ "name": "renamed.xlsx" }), "renamed"),
        ("move", json!({ "parent": b }), "moved"),
    ];
    for (step, body, kind) in steps {
        let path = format!("/api/nodes/{file}");
        let (status, answer) = w.call(Method::PATCH, &path, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{step}: {answer}");
        let rows = w.rows_after(&w.library, seen).await;
        assert_eq!(rows.len(), 1, "{step}: {rows:?}");
        assert_eq!(
            (rows[0].1.as_str(), rows[0].2.as_str()),
            (file.as_str(), kind),
            "{step}"
        );
        assert!(rows[0].0 > last_seq, "{step}");
        last_seq = rows[0].0;
        seen += 1;
    }

    // A save by the seat holder is a new revision.
    let doc = DocId(file.parse().unwrap());
    let seat = FileClient::connect_as(&w.server, doc, &w.root).await;
    let saved = w
        .server
        .http(Some(&w.root))
        .put(w.server.url(&format!("/api/docs/{file}/content")))
        .header("x-sharecraft-seat", seat.token().unwrap())
        .body("first bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    // The revision may reach the database a moment after the answer.
    let mut tries = 0;
    while w.rows_after(&w.library, seen).await.is_empty() && tries < 50 {
        tries += 1;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let rows = w.rows_after(&w.library, seen).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str()),
        (file.as_str(), "revised")
    );
    assert!(rows[0].0 > last_seq);
    last_seq = rows[0].0;
    seen += 1;

    let (status, _) = w
        .call(Method::DELETE, &format!("/api/nodes/{file}"), None)
        .await;
    assert!(status.is_success(), "{status}");
    let rows = w.rows_after(&w.library, seen).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str()),
        (file.as_str(), "deleted")
    );
    assert!(rows[0].0 > last_seq);

    // The reader's view: the newest row of each node, lowest number first.
    let db = w.server.records_db();
    let library = node(&w.library);
    // (Other tests' open transactions can hold the server-wide horizon back a moment.)
    let (mut changes, mut bookmark) = db.changes_after(library, 0, 100).await.unwrap();
    for _ in 0..100 {
        if changes.iter().any(|c| c.node == node(&file)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        (changes, bookmark) = db.changes_after(library, 0, 100).await.unwrap();
    }
    let kinds: Vec<_> = changes
        .iter()
        .filter(|c| [&a, &b, &file].iter().any(|id| node(id) == c.node))
        .map(|c| (c.node, c.what))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (node(&a), ChangeKind::Created),
            (node(&b), ChangeKind::Created),
            (node(&file), ChangeKind::Deleted)
        ]
    );
    assert!(
        changes
            .windows(2)
            .all(|pair| (pair[0].xid, pair[0].seq) < (pair[1].xid, pair[1].seq))
    );
    // The bookmark is a horizon above every transaction read, and a read from it is empty.
    assert!(changes.iter().all(|c| c.xid < bookmark.at));
    assert!(db.latest_change(library).await.unwrap() >= bookmark.at);
    assert_eq!(db.change_floor(library).await.unwrap(), 0);
    let (none, same) = db.changes_after(library, bookmark, 100).await.unwrap();
    assert!(none.is_empty() && same.at >= bookmark.at);
    // Paging by one row: each of A and B is a transaction of its own.
    let first = changes.iter().position(|c| c.node == node(&a)).unwrap();
    let (paged, next) = db
        .changes_after(library, changes[first].xid, 1)
        .await
        .unwrap();
    assert_eq!(paged.len(), 1);
    assert_eq!(paged[0].node, node(&a));
    assert_eq!((next.at, next.seq), (paged[0].xid, Some(paged[0].seq)));
    let (rest, _) = db.changes_after(library, next, 100).await.unwrap();
    assert_eq!(rest[0].node, node(&b));
}

/// The transaction number a change row was written in.
async fn xid_of(w: &World, seq: i64) -> i64 {
    sqlx::query_scalar("select xid::text::bigint from node_changes where seq = $1")
        .bind(seq)
        .fetch_one(w.server.records_db().test_pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn delete_and_purge_in_one_statement_is_recorded() {
    let w = world().await;
    let a = w.folder(&w.library, "A").await;
    let seen = w.rows(&w.library).await.len();
    sqlx::query(
        "update nodes set deleted_at = now(), deleted_with = id, purged_at = now() where id = $1",
    )
    .bind(a.parse::<Uuid>().unwrap())
    .execute(w.server.records_db().test_pool())
    .await
    .unwrap();
    let rows = w.rows_after(&w.library, seen).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str()),
        (a.as_str(), "deleted")
    );
}
#[tokio::test]
async fn feed_waits_for_open_transactions() {
    let w = world().await;
    let db = w.server.records_db();
    let library = node(&w.library);
    let a = w.folder(&w.library, "A").await;
    let b = w.folder(&w.library, "B").await;
    let start = db.latest_change(library).await.unwrap();

    // A transaction renames A and stays open; B is renamed and committed after it began.
    let mut open = db.test_pool().begin().await.unwrap();
    sqlx::query("update nodes set name = 'A open' where id = $1")
        .bind(a.parse::<Uuid>().unwrap())
        .execute(&mut *open)
        .await
        .unwrap();
    let open_xid: i64 = sqlx::query_scalar("select pg_current_xact_id()::text::bigint")
        .fetch_one(&mut *open)
        .await
        .unwrap();
    let (status, _) = w
        .call(
            Method::PATCH,
            &format!("/api/nodes/{b}"),
            Some(json!({ "name": "B2" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // The reader's horizon stops at the open transaction, so neither rename is passed over.
    let (rows, horizon) = db.changes_after(library, start, 100).await.unwrap();
    // (Other tests' changes on the same server may be among the rows; the renames are not.)
    assert!(
        rows.iter()
            .all(|c| c.node != node(&a) && c.node != node(&b)),
        "{rows:?}"
    );
    assert!(horizon.at <= open_xid, "{horizon:?} {open_xid}");

    open.commit().await.unwrap();
    // Other transactions on the same database server (the horizon is server-wide) may hold the
    // horizon back a moment, so read on from each bookmark until both renames have come.
    let mut seen = Vec::new();
    let mut bookmark = horizon;
    for _ in 0..100 {
        let (rows, next) = db.changes_after(library, bookmark, 100).await.unwrap();
        seen.extend(rows.iter().map(|c| (c.node, c.what)));
        bookmark = next;
        if seen.len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        seen,
        vec![
            (node(&a), ChangeKind::Renamed),
            (node(&b), ChangeKind::Renamed)
        ]
    );
    assert!(bookmark.at > horizon.at);
}

/// A row whose change number is lower but whose transaction is newer (and commits last) must
/// not be hidden by a row of the same node with a higher number from an older transaction.
#[tokio::test]
async fn lower_number_from_newer_transaction_is_not_hidden() {
    let w = world().await;
    let db = w.server.records_db();
    let library = node(&w.library);
    let a = w.folder(&w.library, "A").await;
    let a_id = a.parse::<Uuid>().unwrap();
    let start = db.latest_change(library).await.unwrap();

    // Transaction `older` gets its transaction number first; `newer` gets a higher one and then
    // draws the lower change number; `older` then records its row (a higher change number) and
    // commits first.
    let pool = db.test_pool();
    let mut older = pool.begin().await.unwrap();
    let older_xid: i64 = sqlx::query_scalar("select pg_current_xact_id()::text::bigint")
        .fetch_one(&mut *older)
        .await
        .unwrap();
    let mut newer = pool.begin().await.unwrap();
    sqlx::query("insert into node_changes (library_id, node_id, what) values ($1, $2, 'access')")
        .bind(w.library.parse::<Uuid>().unwrap())
        .bind(a_id)
        .execute(&mut *newer)
        .await
        .unwrap();
    sqlx::query("insert into node_changes (library_id, node_id, what) values ($1, $2, 'renamed')")
        .bind(w.library.parse::<Uuid>().unwrap())
        .bind(a_id)
        .execute(&mut *older)
        .await
        .unwrap();
    let (low, high): (i64, i64) = (
        sqlx::query_scalar("select seq from node_changes where what = 'access' and node_id = $1")
            .bind(a_id)
            .fetch_one(&mut *newer)
            .await
            .unwrap(),
        sqlx::query_scalar("select seq from node_changes where what = 'renamed' and node_id = $1")
            .bind(a_id)
            .fetch_one(&mut *older)
            .await
            .unwrap(),
    );
    assert!(low < high);
    older.commit().await.unwrap();

    // The reader passes the committed row and stops at the open transaction.
    let mut bookmark = records::ChangePos::from(start);
    let mut first = Vec::new();
    for _ in 0..100 {
        let (rows, next) = db.changes_after(library, bookmark, 100).await.unwrap();
        first.extend(rows.iter().map(|c| (c.node, c.what)));
        bookmark = next;
        if bookmark.at > older_xid {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(bookmark.at > older_xid);
    assert!(
        first.contains(&(node(&a), ChangeKind::Renamed)),
        "{first:?}"
    );

    newer.commit().await.unwrap();
    let mut later = Vec::new();
    for _ in 0..100 {
        let (rows, next) = db.changes_after(library, bookmark, 100).await.unwrap();
        later.extend(rows.iter().map(|c| (c.node, c.what)));
        bookmark = next;
        if !later.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(later.contains(&(node(&a), ChangeKind::Access)), "{later:?}");
    // And a sweep keeps the newer transaction's row.
    db.sweep_changes(OffsetDateTime::now_utc()).await.unwrap();
    let kept: Vec<_> = w
        .rows(&w.library)
        .await
        .into_iter()
        .filter(|r| r.1 == a)
        .map(|r| r.2)
        .collect();
    assert_eq!(kept, vec!["access".to_owned()]);
}

#[tokio::test]
async fn no_change_lost_across_concurrent_writers() {
    let w = std::sync::Arc::new(world().await);
    let second = w.library_two().await;
    let libraries = [w.library.clone(), second];

    let mut writers = Vec::new();
    for writer in 0..4 {
        let (w, libraries) = (w.clone(), libraries.clone());
        writers.push(tokio::spawn(async move {
            let mut made = Vec::new();
            for step in 0..5 {
                let which = (writer + step) % 2;
                let id = w
                    .folder(&libraries[which], &format!("w{writer}-{step}"))
                    .await;
                made.push((which, id));
            }
            made
        }));
    }

    // Read from bookmark 0 while they write, in small pages, then once more when they are done.
    let db = w.server.records_db();
    let mut bookmarks = [records::ChangePos::from(0); 2];
    let mut counts: std::collections::HashMap<NodeId, u32> = std::collections::HashMap::new();
    async fn drain(
        db: &records::Db,
        libraries: &[String; 2],
        mut bookmarks: [records::ChangePos; 2],
    ) -> (Vec<NodeId>, [records::ChangePos; 2]) {
        let mut got = Vec::new();
        for (which, library) in libraries.iter().enumerate() {
            loop {
                let (rows, next) = db
                    .changes_after(node(library), bookmarks[which], 3)
                    .await
                    .unwrap();
                got.extend(rows.iter().map(|c| c.node));
                bookmarks[which] = next;
                if rows.len() < 3 {
                    break;
                }
            }
        }
        (got, bookmarks)
    }
    while !writers.iter().all(tokio::task::JoinHandle::is_finished) {
        let (got, next) = drain(&db, &libraries, bookmarks).await;
        bookmarks = next;
        for id in got {
            *counts.entry(id).or_default() += 1;
        }
    }
    let mut made = Vec::new();
    for writer in writers {
        made.extend(writer.await.unwrap());
    }
    // Transactions of other tests on the same server may hold the horizon back for a moment, so
    // keep reading from the bookmarks until every change has come.
    for _ in 0..100 {
        let (got, next) = drain(&db, &libraries, bookmarks).await;
        bookmarks = next;
        for id in got {
            *counts.entry(id).or_default() += 1;
        }
        if made.iter().all(|(_, id)| counts.contains_key(&node(id))) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(made.len(), 20);
    for (_, id) in &made {
        assert_eq!(counts.get(&node(id)), Some(&1), "{id}");
    }
    assert!(counts.values().all(|n| *n == 1), "{counts:?}");
}

#[tokio::test]
async fn group_membership_change_records_access() {
    let w = world().await;
    let vic = w.server.user("Vic").await;
    let (status, groups) = w
        .call(Method::GET, &format!("/api/sites/{}/groups", w.site), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{groups}");
    let members = groups
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["purpose"] == "members")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let folder = w.folder(&w.library, "For the group").await;
    let (status, answer) = w
        .call(
            Method::PUT,
            &format!("/api/nodes/{folder}/access"),
            Some(json!({ "group": members, "role": "viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    let seen = w.rows(&w.library).await.len();

    let (status, answer) = w
        .call(
            Method::POST,
            &format!("/api/groups/{members}/members"),
            Some(json!({ "email": vic.email })),
        )
        .await;
    assert!(status.is_success(), "{status} {answer}");
    let rows = w.rows_after(&w.library, seen).await;
    assert!(
        rows.iter().any(|r| r.1 == folder && r.2 == "access"),
        "{rows:?}"
    );

    let seen = w.rows(&w.library).await.len();
    let (status, answer) = w
        .call(
            Method::DELETE,
            &format!("/api/groups/{members}/members/{}", vic.id.0),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {answer}");
    let rows = w.rows_after(&w.library, seen).await;
    assert!(
        rows.iter().any(|r| r.1 == folder && r.2 == "access"),
        "{rows:?}"
    );
}

#[tokio::test]
async fn move_between_libraries_records_both() {
    let w = world().await;
    let second = w.library_two().await;
    let folder = w.folder(&w.library, "Moving").await;
    let inside = w.file(&folder, "inside.xlsx").await;
    let before_one = w.rows(&w.library).await.len();
    let before_two = w.rows(&second).await.len();
    let key = w.key_for(&w.root).await;
    let listing = list_all(&w, &key, &second).await;

    let (status, answer) = w
        .call(
            Method::PATCH,
            &format!("/api/nodes/{folder}"),
            Some(json!({ "parent": second })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let in_two: Vec<_> = w.rows_after(&second, before_two).await;
    let in_one: Vec<_> = w.rows_after(&w.library, before_one).await;
    for (rows, which) in [(&in_two, "new library"), (&in_one, "old library")] {
        let mut nodes: Vec<_> = rows.iter().map(|r| r.1.as_str()).collect();
        nodes.sort_unstable();
        let mut expected = vec![folder.as_str(), inside.as_str()];
        expected.sort_unstable();
        assert_eq!(nodes, expected, "{which}: {rows:?}");
        assert!(rows.iter().all(|r| r.2 == "moved"), "{which}: {rows:?}");
    }

    // The folder's version is the newest change of the library it is in now, even when the
    // old library's row of the move was numbered last (made so here, whatever order the trigger
    // numbered them in).
    sqlx::query("insert into node_changes (library_id, node_id, what) values ($1, $2, 'moved')")
        .bind(w.library.parse::<Uuid>().unwrap())
        .bind(folder.parse::<Uuid>().unwrap())
        .execute(w.server.records_db().test_pool())
        .await
        .unwrap();
    let newest_in_two: i64 = sqlx::query_scalar(
        "select max(seq) from node_changes where library_id = $1 and node_id = $2",
    )
    .bind(second.parse::<Uuid>().unwrap())
    .bind(folder.parse::<Uuid>().unwrap())
    .fetch_one(w.server.records_db().test_pool())
    .await
    .unwrap();
    let facts = w
        .server
        .records_db()
        .sync_node_facts(&[node(&folder)])
        .await
        .unwrap();
    assert_eq!(facts[&node(&folder)].seq, Some(newest_in_two));
    // And the item route and the change list agree.
    let (items, _, _) = read_until(&w, &key, &second, listing.bookmark, |items| {
        count(items, &folder) > 0
    })
    .await;
    let answer = reqwest::Client::new()
        .get(
            w.server
                .url(&format!("/api/sync/v1/libraries/{second}/items/{folder}")),
        )
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let one: Value = answer.json().await.unwrap();
    assert_eq!(one["version"], item(&items, &folder)["version"], "{one}");
}

#[tokio::test]
async fn restore_records_the_subtree() {
    let w = world().await;
    let folder = w.folder(&w.library, "Bin me").await;
    for name in ["one.xlsx", "two.xlsx", "three.xlsx"] {
        w.file(&folder, name).await;
    }
    let (status, _) = w
        .call(Method::DELETE, &format!("/api/nodes/{folder}"), None)
        .await;
    assert!(status.is_success(), "{status}");
    let deleted = w
        .rows(&w.library)
        .await
        .iter()
        .filter(|r| r.2 == "deleted")
        .count();
    assert_eq!(deleted, 4);

    let (status, answer) = w
        .call(Method::POST, &format!("/api/bin/{folder}/restore"), None)
        .await;
    assert!(status.is_success(), "{status} {answer}");
    let restored = w
        .rows(&w.library)
        .await
        .iter()
        .filter(|r| r.2 == "restored")
        .count();
    assert_eq!(restored, 4);
}

#[tokio::test]
async fn access_change_records_the_scope() {
    let w = world().await;
    let vic = w.server.user("Vic").await;
    let folder = w.folder(&w.library, "Private").await;
    let inside = w.file(&folder, "inside.xlsx").await;
    let seen = w.rows(&w.library).await.len();

    let (status, answer) = w
        .call(
            Method::PUT,
            &format!("/api/nodes/{folder}/access"),
            Some(json!({ "email": vic.email, "role": "viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");

    let rows = w.rows_after(&w.library, seen).await;
    assert!(!rows.is_empty());
    assert!(
        rows.iter().all(|r| r.1 == folder && r.2 == "access"),
        "only the scope node, as access: {rows:?}"
    );
    assert!(rows.iter().all(|r| r.1 != inside));
}

#[tokio::test]
async fn sweep_keeps_newest_and_raises_floor() {
    let w = world().await;
    let db = w.server.records_db();
    let library = node(&w.library);

    // X is made and renamed: its first row is superseded. Y is made and deleted: both go in time,
    // the delete raising the floor. Z is made after, and stays.
    let x = w.folder(&w.library, "X").await;
    let (status, _) = w
        .call(
            Method::PATCH,
            &format!("/api/nodes/{x}"),
            Some(json!({ "name": "X2" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let y = w.folder(&w.library, "Y").await;
    let (status, _) = w
        .call(Method::DELETE, &format!("/api/nodes/{y}"), None)
        .await;
    assert!(status.is_success());
    let z = w.folder(&w.library, "Z").await;

    let all = w.rows(&w.library).await;
    let y_deleted = all.iter().find(|r| r.1 == y && r.2 == "deleted").unwrap().0;
    let y_xid = xid_of(&w, y_deleted).await;
    let mine = |rows: Vec<(i64, String, String)>| -> Vec<(String, String)> {
        rows.into_iter()
            .filter(|r| [&x, &y, &z].contains(&&r.1))
            .map(|r| (r.1, r.2))
            .collect()
    };

    // Today only the superseded rows go: X's creation, Y's creation. Nothing is old enough. (The
    // server's own hourly sweeper may have done it first, so the count is not asserted.)
    db.sweep_changes(OffsetDateTime::now_utc()).await.unwrap();
    let today = mine(w.rows(&w.library).await);
    assert_eq!(
        today,
        vec![
            (x.clone(), "renamed".to_owned()),
            (y.clone(), "deleted".to_owned()),
            (z.clone(), "created".to_owned())
        ],
        "{all:?}"
    );
    assert_eq!(db.change_floor(library).await.unwrap(), 0);

    // Thirty-one days on, Y's delete is old enough.
    let later = OffsetDateTime::now_utc() + Duration::days(31);
    let dropped = db.sweep_changes(later).await.unwrap();
    assert_eq!(dropped, 1);
    // The floor is one past the transaction of the dropped delete: a bookmark at or below that
    // transaction needed the row.
    assert_eq!(db.change_floor(library).await.unwrap(), y_xid + 1);

    let kept = mine(w.rows(&w.library).await);
    assert_eq!(
        kept,
        vec![(x, "renamed".to_owned()), (z, "created".to_owned())]
    );
    assert_eq!(db.sweep_changes(later).await.unwrap(), 0);
}

// ---- The change list over HTTP, as DriveCraft reads it (design 5.3, D252 to D254). ----

const REDIRECT: &str = "http://127.0.0.1:50321/";

impl World {
    /// Gives `user` the role `role` on `node`.
    async fn grant(&self, node: &str, user: &TestUser, role: &str) {
        let (status, body) = self
            .call(
                Method::PUT,
                &format!("/api/nodes/{node}/access"),
                Some(json!({ "email": user.email, "role": role })),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    /// Removes `user`'s own assignment on `node` (breaking its inheritance first).
    async fn unshare(&self, node: &str, user: &TestUser) {
        let (status, body) = self
            .call(
                Method::DELETE,
                &format!("/api/nodes/{node}/access/user/{}", user.id.0),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    /// The key of `user`'s PC, signed in as DriveCraft does.
    async fn key_for(&self, user: &TestUser) -> String {
        let verifier = format!("verifier-{}", Uuid::new_v4().simple());
        let code = self
            .server
            .records_db()
            .add_device_code(
                user.id,
                "Test PC",
                &records::pkce_challenge(&verifier),
                REDIRECT,
            )
            .await
            .unwrap();
        let answer = reqwest::Client::new()
            .post(self.server.url("/api/sync/v1/keys"))
            .json(&json!({ "code": code, "verifier": verifier }))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        let body: Value = answer.json().await.unwrap();
        body["key"].as_str().unwrap().to_owned()
    }

    /// `GET /api/sync/v1/libraries/{library}/changes{query}` with `key`: status and body text.
    async fn sync(&self, key: &str, library: &str, query: &str) -> (StatusCode, String) {
        let answer = reqwest::Client::builder()
            .timeout(common::TIMEOUT)
            .build()
            .unwrap()
            .get(
                self.server
                    .url(&format!("/api/sync/v1/libraries/{library}/changes{query}")),
            )
            .bearer_auth(key)
            .send()
            .await
            .unwrap();
        (answer.status(), answer.text().await.unwrap())
    }

    /// Makes `names` files in `parent` straight in the database (fast, for the big libraries).
    async fn add_files(&self, parent: &str, names: &[String]) -> Vec<String> {
        let ids: Vec<Uuid> = names.iter().map(|_| Uuid::new_v4()).collect();
        let pool = self.server.records_db().test_pool().clone();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "insert into nodes (id, kind, parent_id, site_id, name, created_by, created_at) \
             select t.id, 'document', $3, $4, t.name, $5, now() \
             from unnest($1::uuid[], $2::text[]) as t(id, name)",
        )
        .bind(&ids)
        .bind(names)
        .bind(parent.parse::<Uuid>().unwrap())
        .bind(self.site.parse::<Uuid>().unwrap())
        .bind(self.root.id.0)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "insert into documents (id, name, created_by, created_at, editor) \
             select t.id, t.name, $3, now(), 'text' \
             from unnest($1::uuid[], $2::text[]) as t(id, name)",
        )
        .bind(&ids)
        .bind(names)
        .bind(self.root.id.0)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        ids.iter().map(ToString::to_string).collect()
    }
}

/// Everything a full listing answered.
struct Listing {
    items: Vec<Value>,
    /// How many items each page held.
    pages: Vec<usize>,
    bookmark: String,
    /// The text of every answer, for checking what was never said.
    raw: String,
}

/// Lists the library as `key` does: from the top, page after page, until the bookmark.
async fn list_all(w: &World, key: &str, library: &str) -> Listing {
    let mut listing = Listing {
        items: Vec::new(),
        pages: Vec::new(),
        bookmark: String::new(),
        raw: String::new(),
    };
    let mut query = String::new();
    loop {
        let (status, text) = w.sync(key, library, &query).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        let items = body["items"].as_array().unwrap();
        listing.pages.push(items.len());
        listing.items.extend(items.iter().cloned());
        listing.raw.push_str(&text);
        match (body["next"].as_str(), body["bookmark"].as_str()) {
            (Some(next), None) => query = format!("?page={next}"),
            (None, Some(bookmark)) => {
                bookmark.clone_into(&mut listing.bookmark);
                return listing;
            }
            other => panic!("exactly one of next and bookmark: {other:?} {text}"),
        }
    }
}

/// How often `id` is among `items`.
fn count(items: &[Value], id: &str) -> usize {
    items.iter().filter(|item| item["id"] == id).count()
}

/// The item for `id`.
fn item<'a>(items: &'a [Value], id: &str) -> &'a Value {
    items
        .iter()
        .find(|item| item["id"] == id)
        .unwrap_or_else(|| panic!("no item {id} in {items:?}"))
}

/// Reads the changes from `bookmark`, and again from each answer's bookmark, until `done` is
/// satisfied by everything read so far: other tests' open transactions can hold the horizon back
/// for a moment, so a change may come a read or two late. Answers every read's `bookmark` only
/// (never `next`). Returns the items, the bookmark to go on from and the text of every answer.
async fn read_until(
    w: &World,
    key: &str,
    library: &str,
    mut bookmark: String,
    done: impl Fn(&[Value]) -> bool,
) -> (Vec<Value>, String, String) {
    let mut all = Vec::new();
    let mut raw = String::new();
    for _ in 0..100 {
        let (status, text) = w.sync(key, library, &format!("?after={bookmark}")).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        assert!(body["next"].is_null(), "{text}");
        all.extend(body["items"].as_array().unwrap().iter().cloned());
        raw.push_str(&text);
        bookmark = body["bookmark"].as_str().unwrap().to_owned();
        if done(&all) {
            return (all, bookmark, raw);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the changes never came: {all:?}");
}

/// A library of 1,203 items: folders A, B and C, one file in A and 1,199 below the library.
/// Answers the file inside A and the ids of those at the top, in name order.
async fn big_library(w: &World) -> (String, Vec<String>) {
    let a = w.folder(&w.library, "A").await;
    w.folder(&w.library, "B").await;
    w.folder(&w.library, "C").await;
    let inside = w.file(&a, "inside.xlsx").await;
    let names: Vec<String> = (0..1199).map(|n| format!("f{n:04}.txt")).collect();
    let top = w.add_files(&w.library, &names).await;
    (inside, top)
}

#[tokio::test]
async fn first_listing_pages_and_ends_with_a_bookmark() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let (inside, top) = big_library(&w).await;

    let listing = list_all(&w, &key, &w.library).await;
    assert_eq!(listing.pages, vec![500, 500, 203]);
    assert_eq!(listing.items.len(), 1203);
    // Every item once, and every parent (the library at the top) listed before its contents.
    let mut seen = std::collections::HashSet::from([w.library.clone()]);
    for item in &listing.items {
        let id = item["id"].as_str().unwrap().to_owned();
        assert!(
            seen.contains(item["parent"].as_str().unwrap()),
            "parent after child: {item}"
        );
        assert!(seen.insert(id), "twice: {item}");
        assert_eq!(item["removed"], false);
        assert_eq!(item["no_access"], false);
    }
    assert_eq!(
        item(&listing.items, &inside)["parent"],
        listing.items[0]["id"]
    );
    assert_eq!(listing.items[0]["kind"], "folder");
    assert_eq!(listing.items[0]["name"], "A");
    assert_eq!(item(&listing.items, &top[0])["kind"], "file");
    assert!(!listing.bookmark.is_empty());

    // A first listing that is not past the end, and a library nobody may open.
    let stranger = w.server.user("Stranger").await;
    let other = w.key_for(&stranger).await;
    let (status, text) = w.sync(&other, &w.library, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    let (status, _) = w.sync(&other, &w.library, "?page=!!").await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test]
async fn listing_misses_nothing_changed_during_it() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    // (The file in folder A is a real one, made through the routes, so it can be renamed.)
    let (inside, _) = big_library(&w).await;

    // Page 1 is read; then an item on it is renamed and one is added.
    let (status, text) = w.sync(&key, &w.library, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let first: Value = serde_json::from_str(&text).unwrap();
    let on_first_page = inside;
    assert_eq!(count(first["items"].as_array().unwrap(), &on_first_page), 1);
    let (status, answer) = w
        .call(
            Method::PATCH,
            &format!("/api/nodes/{on_first_page}"),
            Some(json!({ "name": "renamed-during.xlsx" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let added = w.file(&w.library, "added-during.xlsx").await;

    // The listing is finished from its token.
    let mut next = first["next"].as_str().unwrap().to_owned();
    let bookmark = loop {
        let (status, text) = w.sync(&key, &w.library, &format!("?page={next}")).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        match body["next"].as_str() {
            Some(token) => token.clone_into(&mut next),
            None => break body["bookmark"].as_str().unwrap().to_owned(),
        }
    };

    // Both are in the next bookmark reads, each once.
    let (items, _, _) = read_until(&w, &key, &w.library, bookmark, |items| {
        count(items, &on_first_page) > 0 && count(items, &added) > 0
    })
    .await;
    assert_eq!(count(&items, &on_first_page), 1, "{items:?}");
    assert_eq!(count(&items, &added), 1, "{items:?}");
    assert_eq!(item(&items, &on_first_page)["name"], "renamed-during.xlsx");
    assert_eq!(item(&items, &added)["name"], "added-during.xlsx");
}

#[tokio::test]
async fn bookmark_read_reports_each_change_once() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let a = w.folder(&w.library, "A").await;
    let sheet = w.file(&a, "sheet.xlsx").await;
    let listing = list_all(&w, &key, &w.library).await;
    assert_eq!(count(&listing.items, &sheet), 1);

    // A folder is made, the file renamed twice and a file deleted.
    let x = w.folder(&w.library, "X").await;
    let doomed = w.file(&a, "doomed.xlsx").await;
    for name in ["first.xlsx", "second.xlsx"] {
        let (status, _) = w
            .call(
                Method::PATCH,
                &format!("/api/nodes/{sheet}"),
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, _) = w
        .call(Method::DELETE, &format!("/api/nodes/{doomed}"), None)
        .await;
    assert!(status.is_success());

    let (items, bookmark, _) = read_until(&w, &key, &w.library, listing.bookmark, |items| {
        [&x, &sheet, &doomed].iter().all(|id| count(items, id) > 0)
    })
    .await;
    assert_eq!(count(&items, &x), 1);
    assert_eq!(
        count(&items, &sheet),
        1,
        "the newest state, once: {items:?}"
    );
    assert_eq!(item(&items, &sheet)["name"], "second.xlsx");
    assert_eq!(item(&items, &sheet)["parent"], a.as_str());
    assert_eq!(item(&items, &sheet)["kind"], "file");
    assert_eq!(item(&items, &x)["kind"], "folder");
    assert_eq!(item(&items, &x)["parent"], w.library.as_str());
    // A deleted item is a bare id: no name.
    assert_eq!(
        item(&items, &doomed),
        &json!({ "id": doomed, "removed": true })
    );

    // From the new bookmark none of it comes again.
    let (status, text) = w
        .sync(&key, &w.library, &format!("?after={bookmark}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let again: Value = serde_json::from_str(&text).unwrap();
    let again = again["items"].as_array().unwrap();
    assert!(
        [&x, &sheet, &doomed].iter().all(|id| count(again, id) == 0),
        "{again:?}"
    );
}

/// Vic may view the site; its folder `Secret` has permissions of its own that leave Vic out, and
/// holds `salary.xlsx`; folder `Open` holds `plans.xlsx`.
struct Private {
    w: World,
    vic: TestUser,
    vic_key: String,
    open: String,
    secret: String,
    salary: String,
    plans: String,
}

async fn private_world() -> Private {
    let w = world().await;
    let vic = w.server.user("Vic").await;
    w.grant(&w.site, &vic, "viewer").await;
    let open = w.folder(&w.library, "Open").await;
    let plans = w.file(&open, "plans.xlsx").await;
    let secret = w.folder(&w.library, "Board-only").await;
    let salary = w.file(&secret, "salary-2026.xlsx").await;
    w.unshare(&secret, &vic).await;
    let vic_key = w.key_for(&vic).await;
    Private {
        w,
        vic,
        vic_key,
        open,
        secret,
        salary,
        plans,
    }
}

#[tokio::test]
async fn move_out_of_sight_is_removed() {
    let p = private_world().await;
    let w = &p.w;
    let listing = list_all(w, &p.vic_key, &w.library).await;
    assert_eq!(count(&listing.items, &p.plans), 1);
    assert_eq!(count(&listing.items, &p.open), 1);

    // The file goes into the folder Vic may not open.
    let (status, answer) = w
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", p.plans),
            Some(json!({ "parent": p.secret })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let (items, _, raw) = read_until(w, &p.vic_key, &w.library, listing.bookmark, |items| {
        count(items, &p.plans) > 0
    })
    .await;
    // Removed, with nothing else: not its new parent, not its name.
    assert_eq!(
        item(&items, &p.plans),
        &json!({ "id": p.plans, "removed": true, "no_access": true })
    );
    // (The folder's own id may be said, as a bare removed id; its name never is.)
    for secret in ["Board-only", "plans.xlsx"] {
        assert!(!raw.contains(secret), "{secret} in {raw}");
    }
}

#[tokio::test]
async fn hidden_items_never_named() {
    let p = private_world().await;
    let w = &p.w;
    let listing = list_all(w, &p.vic_key, &w.library).await;
    // Absent from the listing, whole.
    assert_eq!(count(&listing.items, &p.secret), 0);
    assert_eq!(count(&listing.items, &p.salary), 0);
    assert_eq!(count(&listing.items, &p.open), 1);
    let mut said = listing.raw.clone();

    // Renamed, a new one made beside it, and the folder renamed: nothing names any of it.
    for (node, name) in [
        (&p.salary, "salary-final.xlsx"),
        (&p.secret, "Board-only-2"),
    ] {
        let (status, answer) = w
            .call(
                Method::PATCH,
                &format!("/api/nodes/{node}"),
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
    let extra = w.file(&p.secret, "also-hidden.xlsx").await;
    let (items, _, raw) = read_until(w, &p.vic_key, &w.library, listing.bookmark, |items| {
        count(items, &p.salary) > 0 && count(items, &extra) > 0 && count(items, &p.secret) > 0
    })
    .await;
    said.push_str(&raw);
    // Each is at most a bare removed id.
    for id in [&p.salary, &extra, &p.secret] {
        assert_eq!(
            item(&items, id),
            &json!({ "id": id, "removed": true, "no_access": true })
        );
    }
    // The raw text of every answer: no name of the hidden folder or of anything in it, old or
    // new. (Their ids may be said, as bare removed items.)
    for name in ["salary", "Board-only", "also-hidden"] {
        assert!(!said.contains(name), "{name} in {said}");
    }
}

#[tokio::test]
async fn access_given_is_relist() {
    let p = private_world().await;
    let w = &p.w;
    let listing = list_all(w, &p.vic_key, &w.library).await;
    assert_eq!(count(&listing.items, &p.secret), 0);

    w.grant(&p.secret, &p.vic, "viewer").await;
    let (items, _, _) = read_until(w, &p.vic_key, &w.library, listing.bookmark, |items| {
        count(items, &p.secret) > 0
    })
    .await;
    let folder = item(&items, &p.secret);
    assert_eq!(folder["relist"], true, "{folder}");
    assert_eq!(folder["kind"], "folder");
    assert_eq!(folder["name"], "Board-only");
    assert_eq!(folder["own_permissions"], true);
    assert_eq!(folder["removed"], false);

    // Listed afresh, the folder and what it holds are there; the change does not show again.
    let again = list_all(w, &p.vic_key, &w.library).await;
    assert_eq!(count(&again.items, &p.secret), 1);
    assert_eq!(count(&again.items, &p.salary), 1);
    assert_eq!(item(&again.items, &p.salary)["parent"], p.secret.as_str());
}

#[tokio::test]
async fn access_then_rename_still_relists() {
    let p = private_world().await;
    let w = &p.w;
    let listing = list_all(w, &p.vic_key, &w.library).await;
    assert_eq!(count(&listing.items, &p.secret), 0);

    // Access is given and the folder renamed before Vic's next read: the newest row is the
    // rename, but the folder still has to be listed again.
    w.grant(&p.secret, &p.vic, "viewer").await;
    let (status, answer) = w
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", p.secret),
            Some(json!({ "name": "Board-renamed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (items, _, _) = read_until(w, &p.vic_key, &w.library, listing.bookmark, |items| {
        count(items, &p.secret) > 0
    })
    .await;
    let folder = item(&items, &p.secret);
    assert_eq!(folder["relist"], true, "{folder}");
    assert_eq!(folder["kind"], "folder");
    assert_eq!(folder["removed"], false);

    // The access row survives a sweep while a rename is the newest row, and goes when a newer
    // access row replaces it.
    let db = w.server.records_db();
    db.sweep_changes(OffsetDateTime::now_utc()).await.unwrap();
    let kinds: Vec<String> = w
        .rows(&w.library)
        .await
        .into_iter()
        .filter(|r| r.1 == p.secret)
        .map(|r| r.2)
        .collect();
    assert!(kinds.contains(&"access".to_owned()), "{kinds:?}");
    w.unshare(&p.secret, &p.vic).await;
    db.sweep_changes(OffsetDateTime::now_utc()).await.unwrap();
    let kinds: Vec<String> = w
        .rows(&w.library)
        .await
        .into_iter()
        .filter(|r| r.1 == p.secret)
        .map(|r| r.2)
        .collect();
    assert_eq!(
        kinds.iter().filter(|k| *k == "access").count(),
        1,
        "{kinds:?}"
    );
}

/// The access row and the rename that supersedes it sit on either side of the horizon (another
/// transaction is open between them): the access row is served, as a relist, on the read the
/// horizon passes it, and the later rename does not hide it.
#[tokio::test]
async fn access_below_the_horizon_is_served_while_a_later_rename_waits() {
    let p = private_world().await;
    let w = &p.w;
    let db = w.server.records_db();
    let library = node(&w.library);
    let start = db.latest_change(library).await.unwrap();
    w.grant(&p.secret, &p.vic, "viewer").await;

    // A transaction that starts after the grant stays open; the rename commits above it.
    let mut open = db.test_pool().begin().await.unwrap();
    let _: i64 = sqlx::query_scalar("select pg_current_xact_id()::text::bigint")
        .fetch_one(&mut *open)
        .await
        .unwrap();
    let (status, answer) = w
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", p.secret),
            Some(json!({ "name": "Board-renamed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    // (Other tests' open transactions may hold the horizon below the grant for a while.)
    let mut pos = records::ChangePos::from(start);
    let mut first = None;
    for _ in 0..100 {
        let (rows, next) = db.changes_after(library, pos, 100).await.unwrap();
        pos = next;
        if let Some(row) = rows.iter().find(|row| row.node == node(&p.secret)) {
            first = Some(row.clone());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let first = first.expect("the folder never came");
    assert!(first.access, "{first:?}");
    assert_eq!(first.what, ChangeKind::Access, "{first:?}");
    open.commit().await.unwrap();
    // The rename comes on a later read.
    let mut renamed = false;
    for _ in 0..100 {
        let (rows, next) = db.changes_after(library, pos, 100).await.unwrap();
        pos = next;
        if rows
            .iter()
            .any(|row| row.node == node(&p.secret) && row.what == ChangeKind::Renamed)
        {
            renamed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(renamed);
}

#[tokio::test]
async fn one_big_transaction_pages_at_500() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let listing = list_all(&w, &key, &w.library).await;

    // One statement makes 1,203 files.
    let names: Vec<String> = (0..1203).map(|n| format!("big{n:04}.txt")).collect();
    let made = w.add_files(&w.library, &names).await;

    let mut bookmark = listing.bookmark;
    let mut sizes = Vec::new();
    let mut ids = Vec::new();
    for _ in 0..100 {
        let (status, text) = w
            .sync(&key, &w.library, &format!("?after={bookmark}"))
            .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        let items = body["items"].as_array().unwrap();
        if !items.is_empty() {
            sizes.push(items.len());
        }
        ids.extend(items.iter().map(|i| i["id"].as_str().unwrap().to_owned()));
        bookmark = body["bookmark"].as_str().unwrap().to_owned();
        if ids.len() >= made.len() && items.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(sizes, vec![500, 500, 203]);
    let unique: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), 1203, "each change once");
    assert!(made.iter().all(|id| unique.contains(id)));
}

#[tokio::test]
async fn limited_path_folder_is_listed_and_parents_resolve() {
    let w = world().await;
    let vic = w.server.user("Vic").await;
    w.grant(&w.site, &vic, "viewer").await;
    // P1 and P2 (inside it) are closed to Vic; only the file deep inside is shared to Vic.
    let p1 = w.folder(&w.library, "P1").await;
    let p2 = w.folder(&p1, "P2").await;
    let shared = w.file(&p2, "shared.xlsx").await;
    w.file(&p1, "secret1.xlsx").await;
    w.file(&p2, "secret2.xlsx").await;
    let other = w.folder(&w.library, "Elsewhere").await;
    w.file(&other, "elsewhere.xlsx").await;
    w.unshare(&p1, &vic).await;
    w.unshare(&other, &vic).await;
    w.grant(&shared, &vic, "viewer").await;
    let key = w.key_for(&vic).await;

    let listing = list_all(&w, &key, &w.library).await;
    let position = |id: &str| {
        listing
            .items
            .iter()
            .position(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("{id} not delivered: {:?}", listing.items))
    };
    assert!(position(&p1) < position(&p2) && position(&p2) < position(&shared));
    assert_eq!(item(&listing.items, &p1)["kind"], "folder");
    assert_eq!(item(&listing.items, &p1)["name"], "P1");
    assert_eq!(item(&listing.items, &p2)["parent"], p1.as_str());
    assert_eq!(item(&listing.items, &shared)["parent"], p2.as_str());
    // Every parent is the library or an item delivered before.
    let mut seen = std::collections::HashSet::from([w.library.clone()]);
    for item in &listing.items {
        assert!(seen.contains(item["parent"].as_str().unwrap()), "{item}");
        seen.insert(item["id"].as_str().unwrap().to_owned());
    }
    // Nothing else in those folders, or beside them, is named.
    for name in ["secret1", "secret2", "Elsewhere", "elsewhere"] {
        assert!(!listing.raw.contains(name), "{name} in {}", listing.raw);
    }
    assert_eq!(count(&listing.items, &other), 0);

    // On the change path a path folder is a folder item with its name, not a hidden one.
    let (status, _) = w
        .call(
            Method::PATCH,
            &format!("/api/nodes/{p1}"),
            Some(json!({ "name": "P1b" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (items, _, raw) = read_until(&w, &key, &w.library, listing.bookmark, |items| {
        count(items, &p1) > 0
    })
    .await;
    assert_eq!(item(&items, &p1)["name"], "P1b");
    assert_eq!(item(&items, &p1)["kind"], "folder");
    assert_eq!(item(&items, &p1)["no_access"], false);
    for name in ["secret1", "secret2", "Elsewhere", "elsewhere"] {
        assert!(!raw.contains(name), "{name} in {raw}");
    }
}

#[tokio::test]
async fn old_bookmark_answers_start_again() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let db = w.server.records_db();
    let listing = list_all(&w, &key, &w.library).await;

    // A folder is made and deleted, and the sweeper drops its delete thirty-one days on: the
    // library's floor passes the bookmark.
    let y = w.folder(&w.library, "Y").await;
    let (status, _) = w
        .call(Method::DELETE, &format!("/api/nodes/{y}"), None)
        .await;
    assert!(status.is_success());
    let later = OffsetDateTime::now_utc() + Duration::days(31);
    db.sweep_changes(later).await.unwrap();
    assert!(db.change_floor(node(&w.library)).await.unwrap() > 0);

    let (status, text) = w
        .sync(&key, &w.library, &format!("?after={}", listing.bookmark))
        .await;
    assert_eq!(status, StatusCode::GONE, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({ "error": "start_again" })
    );
}

#[tokio::test]
async fn live_file_is_marked() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let file = w.file(&w.library, "live.xlsx").await;
    let idle = w.file(&w.library, "idle.xlsx").await;
    let before = list_all(&w, &key, &w.library).await;
    assert_eq!(item(&before.items, &file)["live"], false);

    // Someone holds the editing seat: the file is live.
    let doc = DocId(file.parse().unwrap());
    let seat = FileClient::connect_as(&w.server, doc, &w.root).await;
    assert!(seat.token().is_some());
    let during = list_all(&w, &key, &w.library).await;
    assert_eq!(item(&during.items, &file)["live"], true);
    assert_eq!(item(&during.items, &idle)["live"], false);

    // A change read says so too.
    let (status, _) = w
        .call(
            Method::PATCH,
            &format!("/api/nodes/{file}"),
            Some(json!({ "name": "live2.xlsx" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (items, _, _) = read_until(&w, &key, &w.library, during.bookmark, |items| {
        count(items, &file) > 0
    })
    .await;
    assert_eq!(item(&items, &file)["live"], true);
    drop(seat);
}

/// A library of 100,000 files lists in pages of 500. Slow: run with `cargo xtask scale`.
#[tokio::test]
#[ignore = "takes minutes; run with `cargo xtask scale`"]
async fn scale_100k_lists_in_pages() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    for chunk in 0..10 {
        let names: Vec<String> = (0..10_000)
            .map(|n| format!("file-{:06}.txt", chunk * 10_000 + n))
            .collect();
        w.add_files(&w.library, &names).await;
    }
    let started = std::time::Instant::now();
    let listing = list_all(&w, &key, &w.library).await;
    println!(
        "scale: first listing of 100,000 files in {} pages: {} ms",
        listing.pages.len(),
        started.elapsed().as_millis()
    );
    assert_eq!(listing.items.len(), 100_000);
    assert_eq!(listing.pages.len(), 200);
    assert!(listing.pages.iter().all(|pages| *pages == 500));
    let ids: std::collections::HashSet<_> = listing
        .items
        .iter()
        .map(|item| item["id"].as_str())
        .collect();
    assert_eq!(ids.len(), 100_000);
    // The bookmark can be read from.
    read_until(&w, &key, &w.library, listing.bookmark, |_| true).await;
}
