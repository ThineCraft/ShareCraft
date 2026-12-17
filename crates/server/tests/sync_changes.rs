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
    let changes = db.changes_after(library, 0, 100).await.unwrap();
    let kinds: Vec<_> = changes.iter().map(|c| (c.node, c.what)).collect();
    assert_eq!(
        kinds,
        vec![
            (node(&a), ChangeKind::Created),
            (node(&b), ChangeKind::Created),
            (node(&file), ChangeKind::Deleted)
        ]
    );
    assert!(changes.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    assert_eq!(db.latest_change(library).await.unwrap(), changes[2].seq);
    assert_eq!(db.change_floor(library).await.unwrap(), 0);
    let paged = db.changes_after(library, changes[0].seq, 1).await.unwrap();
    assert_eq!(paged.len(), 1);
    assert_eq!(paged[0].node, node(&b));
}

#[tokio::test]
async fn move_between_libraries_records_both() {
    let w = world().await;
    let second = w.library_two().await;
    let folder = w.folder(&w.library, "Moving").await;
    let inside = w.file(&folder, "inside.xlsx").await;
    let before_one = w.rows(&w.library).await.len();
    let before_two = w.rows(&second).await.len();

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

    // Today only the superseded rows go: X's creation, Y's creation. Nothing is old enough. (The
    // server's own hourly sweeper may have done it first, so the count is not asserted.)
    db.sweep_changes(OffsetDateTime::now_utc()).await.unwrap();
    let today: Vec<_> = w
        .rows(&w.library)
        .await
        .into_iter()
        .map(|r| (r.1, r.2))
        .collect();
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
    assert_eq!(db.change_floor(library).await.unwrap(), y_deleted);

    let kept: Vec<_> = w
        .rows(&w.library)
        .await
        .into_iter()
        .map(|r| (r.1, r.2))
        .collect();
    assert_eq!(
        kept,
        vec![(x, "renamed".to_owned()), (z, "created".to_owned())]
    );
    // The counter does not go back, whatever was dropped.
    let last = w.rows(&w.library).await.last().unwrap().0;
    assert_eq!(db.latest_change(library).await.unwrap(), last);
    assert_eq!(db.sweep_changes(later).await.unwrap(), 0);
}
