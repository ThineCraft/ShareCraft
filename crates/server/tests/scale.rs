//! A library of 100,000 files: breaking and restoring inheritance, listing, the explorer, a
//! rename and the start-up reconcile, each timed against a threshold for a debug build. And a
//! list of 100,000 items: the first and the last page of a query, and a reading of every item.
//! And a list of 1,000,000 items whose Amount changes from text to a currency while a second
//! client reads pages and saves. The list tests fill their list with the test-only generator
//! (D223), so they are built only with the `list-generator` feature, which `cargo xtask scale`
//! turns on; a build without it has just the test that the generator's route is absent.
//!
//! These tests are ignored by `cargo test`: they take minutes. Run them with `cargo xtask scale`,
//! which prints the times. The library is written by a bulk loader that exists only here: one
//! Git commit holding every record, and one database transaction inserting the rows. The list is
//! one Git commit too, and its rows are built by the server's own repair.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use collab_core::ids::{DocId, NodeId};
use common::{TestClient, TestServer, TestUser, config_at, spawn_server};
use gix::object::tree::EntryKind;
use gix::refs::Target;
use gix::refs::transaction::PreviousValue;
use protocol::RemovedReason;
use records::Cursor;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, ORIGIN};
use reqwest::{Method, StatusCode};
use revisions::{Author, Stamp, TreeRecord};
use serde_json::{Value, json};
use uuid::Uuid;

/// Files in the large library's folder.
const FILES: usize = 100_000;
/// Files in the small library's folder, for comparison.
const SMALL_FILES: usize = 100;
/// When the loaded files were made, as their records and rows say.
const CREATED_AT: &str = "2026-11-12T09:00:00Z";

/// Thresholds, for a debug build.
const BREAK_OR_RESTORE: Duration = Duration::from_secs(1);
const LISTING_PAGE: Duration = Duration::from_millis(500);
const EXPLORER: Duration = Duration::from_secs(1);
const RENAME: Duration = Duration::from_secs(2);
const START: Duration = Duration::from_secs(60);

/// The times measured, printed as they are taken and checked against their thresholds at the
/// end, so that one miss does not hide the others.
#[derive(Default)]
struct Times {
    rows: Vec<(String, Duration, Option<Duration>)>,
}

impl Times {
    fn record(&mut self, what: impl Into<String>, took: Duration, limit: Option<Duration>) {
        let what = what.into();
        match limit {
            Some(limit) => println!(
                "scale: {what}: {} ms (threshold {} ms)",
                took.as_millis(),
                limit.as_millis()
            ),
            None => println!("scale: {what}: {} ms (no threshold)", took.as_millis()),
        }
        self.rows.push((what, took, limit));
    }

    /// Prints every time, then fails naming each threshold missed.
    fn check(&self) {
        println!("scale: --- measured ---");
        for (what, took, limit) in &self.rows {
            let verdict = match limit {
                Some(limit) if took > limit => {
                    format!("MISSED (threshold {} ms)", limit.as_millis())
                }
                Some(limit) => format!("ok (threshold {} ms)", limit.as_millis()),
                None => "no threshold".to_owned(),
            };
            println!("scale: {what:<55} {:>8} ms  {verdict}", took.as_millis());
        }
        let missed: Vec<String> = self
            .rows
            .iter()
            .filter(|(_, took, limit)| limit.is_some_and(|limit| *took > limit))
            .map(|(what, took, _)| format!("{what}: {} ms", took.as_millis()))
            .collect();
        assert!(missed.is_empty(), "thresholds missed: {missed:?}");
    }
}

/// A site with its library, a folder in it, and the files the loader put in the folder, named
/// `File 000001.txt` and on, in that order.
struct Library {
    site: NodeId,
    library: NodeId,
    folder: NodeId,
    members: String,
    files: Vec<NodeId>,
}

/// A server with the large library (and the small one, if asked for), the administrator Root
/// and Bob, a member of each site's Members group.
struct World {
    server: TestServer,
    root: TestUser,
    bob: TestUser,
    as_root: reqwest::Client,
    as_bob: reqwest::Client,
    big: Library,
    small: Option<Library>,
}

/// A client sending `user`'s cookie and the server's origin, which waits as long as a slow
/// answer takes, so that a time over its threshold is measured rather than cut off.
fn client(server: &TestServer, user: &TestUser) -> reqwest::Client {
    let mut headers = HeaderMap::new();
    headers.insert(ORIGIN, HeaderValue::from_str(&server.origin()).unwrap());
    headers.insert(COOKIE, HeaderValue::from_str(&user.cookie).unwrap());
    reqwest::Client::builder()
        .default_headers(headers)
        .timeout(Duration::from_secs(300))
        .build()
        .unwrap()
}

/// Sends one request and returns its status, JSON body (`null` when empty) and how long it
/// took to answer in full.
async fn call(
    client: &reqwest::Client,
    server: &TestServer,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value, Duration) {
    let started = Instant::now();
    let mut request = client.request(method, server.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let bytes = response.bytes().await.unwrap();
    let took = started.elapsed();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, body, took)
}

fn node(value: &Value) -> NodeId {
    NodeId(Uuid::parse_str(value.as_str().unwrap()).unwrap())
}

impl World {
    async fn new(small: bool, times: &mut Times) -> World {
        let server = spawn_server().await;
        let root = server.admin("Root").await;
        let bob = server.user("Bob").await;
        let as_root = client(&server, &root);
        let as_bob = client(&server, &bob);
        let mut world = World {
            server,
            root,
            bob,
            as_root,
            as_bob,
            big: Library::empty(),
            small: None,
        };
        world.big = world.library("Big", "Bulk").await;
        let mut batches = vec![(world.big.site, world.big.folder, FILES)];
        if small {
            let library = world.library("Small", "Few").await;
            batches.push((library.site, library.folder, SMALL_FILES));
            world.small = Some(library);
        }
        let started = Instant::now();
        let mut loaded = load(&world.server, &world.root, &batches).await;
        let count: usize = batches.iter().map(|b| b.2).sum();
        times.record(
            format!("bulk load ({count} files, one commit, one transaction)"),
            started.elapsed(),
            None,
        );
        world.big.files = loaded.remove(0);
        if let Some(library) = world.small.as_mut() {
            library.files = loaded.remove(0);
        }
        world
    }

    async fn call(
        &self,
        as_bob: bool,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value, Duration) {
        let client = if as_bob { &self.as_bob } else { &self.as_root };
        call(client, &self.server, method, path, body).await
    }

    /// Makes a site named `site` as Root, with a folder `folder` in its library, and adds Bob
    /// to its Members group.
    async fn library(&self, site: &str, folder: &str) -> Library {
        let (status, body, _) = self
            .call(
                false,
                Method::POST,
                "/api/sites",
                Some(json!({ "name": site })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let site = node(&body["id"]);
        let (_, page, _) = self
            .call(
                false,
                Method::GET,
                &format!("/api/nodes/{}/children", site.0),
                None,
            )
            .await;
        let library = node(&page["items"][0]["id"]);
        let (status, body, _) = self
            .call(
                false,
                Method::POST,
                &format!("/api/nodes/{}/children", library.0),
                Some(json!({ "kind": "folder", "name": folder })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let folder = node(&body["id"]);
        let (_, groups, _) = self
            .call(
                false,
                Method::GET,
                &format!("/api/sites/{}/groups", site.0),
                None,
            )
            .await;
        let members = groups
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["purpose"] == "members")
            .expect("a site has a Members group")["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (status, body, _) = self
            .call(
                false,
                Method::POST,
                &format!("/api/groups/{members}/members"),
                Some(json!({ "email": self.bob.email })),
            )
            .await;
        assert!(status.is_success(), "{status} {body}");
        Library {
            site,
            library,
            folder,
            members,
            files: Vec::new(),
        }
    }

    /// Times making `node` a scope of its own, then making it inherit again.
    async fn break_and_restore(&self, times: &mut Times, what: &str, node: NodeId) {
        let path = format!("/api/nodes/{}/inheritance", node.0);
        for (inherit, verb) in [(false, "break"), (true, "restore")] {
            let (status, body, took) = self
                .call(
                    false,
                    Method::POST,
                    &path,
                    Some(json!({ "inherit": inherit })),
                )
                .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
            times.record(format!("{verb} {what}"), took, Some(BREAK_OR_RESTORE));
        }
    }

    async fn count(&self, query: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(query.to_owned()))
            .fetch_one(self.server.db.db.test_pool())
            .await
            .unwrap()
    }

    /// The number of commits on `main`.
    fn commits(&self) -> usize {
        let repo = gix::open(self.server.library()).unwrap();
        let tip = repo.find_reference("refs/heads/main").unwrap().id();
        repo.rev_walk([tip]).all().unwrap().count()
    }
}

impl Library {
    fn empty() -> Library {
        Library {
            site: NodeId(Uuid::nil()),
            library: NodeId(Uuid::nil()),
            folder: NodeId(Uuid::nil()),
            members: String::new(),
            files: Vec::new(),
        }
    }
}

/// The name of the `n`th loaded file, counting from 1.
fn file_name(n: usize) -> String {
    format!("File {n:06}.txt")
}

/// The bulk loader, for these tests only: puts `count` text files, named by [`file_name`], into
/// each `(site, folder, count)` of `batches`, created by `by`: their records in one Git commit
/// on `main` (the tree's sub-folders written directly), then their nodes and documents in one
/// database transaction, inserted from arrays with `unnest`, and the tables analysed as
/// PostgreSQL's autovacuum would soon do. Returns the files of each batch, in name order.
async fn load(
    server: &TestServer,
    by: &TestUser,
    batches: &[(NodeId, NodeId, usize)],
) -> Vec<Vec<NodeId>> {
    let author = Author {
        id: by.id.0.to_string(),
        name: "Root".into(),
    };
    let mut records = Vec::new();
    let mut files = Vec::new();
    for &(site, folder, count) in batches {
        let mut ids = Vec::with_capacity(count);
        for n in 1..=count {
            let id = Uuid::new_v4();
            ids.push(NodeId(id));
            records.push(TreeRecord {
                schema: 1,
                id,
                kind: "document".into(),
                parent: Some(folder.0),
                site: site.0,
                name: file_name(n),
                created: Stamp {
                    at: CREATED_AT.into(),
                    by: author.clone(),
                },
                deleted: None,
                bin_stage: None,
                deleted_with: None,
                purged: None,
            });
        }
        files.push(ids);
    }

    let library = server.library();
    let written = records.clone();
    let commit_author = author.clone();
    tokio::task::spawn_blocking(move || commit_records(&library, &written, &commit_author))
        .await
        .unwrap();

    let ids: Vec<Uuid> = records.iter().map(|r| r.id).collect();
    let parents: Vec<Uuid> = records.iter().map(|r| r.parent.unwrap()).collect();
    let sites: Vec<Uuid> = records.iter().map(|r| r.site).collect();
    let names: Vec<String> = records.iter().map(|r| r.name.clone()).collect();
    let pool = server.db.db.test_pool();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "insert into nodes (id, kind, parent_id, site_id, name, created_by, created_at) \
         select t.id, 'document', t.parent, t.site, t.name, $5, $6::timestamptz \
         from unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::text[]) as t(id, parent, site, name)",
    )
    .bind(&ids)
    .bind(&parents)
    .bind(&sites)
    .bind(&names)
    .bind(by.id.0)
    .bind(CREATED_AT)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into documents (id, name, created_by, created_at, editor) \
         select t.id, t.name, $3, $4::timestamptz, 'text' \
         from unnest($1::uuid[], $2::text[]) as t(id, name)",
    )
    .bind(&ids)
    .bind(&names)
    .bind(by.id.0)
    .bind(CREATED_AT)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("analyze nodes, documents")
        .execute(pool)
        .await
        .unwrap();
    files
}

/// Opens the library repository at `library`.
fn open(library: &Path) -> gix::Repository {
    gix::open_opts(library, gix::open::Options::isolated()).unwrap()
}

/// Writes the file of each of `records` into the library repository at `library`, from several
/// threads, as the server writes it. Returns the blobs in the same order.
fn write_blobs<T: serde::Serialize + Sync>(library: &Path, records: &[T]) -> Vec<gix::ObjectId> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
    let chunk = records.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let workers: Vec<_> = records
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    let repo = open(library);
                    part.iter()
                        .map(|record| {
                            let mut bytes = serde_json::to_vec_pretty(record).unwrap();
                            bytes.push(b'\n');
                            repo.write_blob(&bytes).unwrap().detach()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    })
}

/// Writes `records` into the library repository at `library` as one commit by `author` on
/// `main`, which `refs/sharecraft/tree` follows: the blobs from several threads, then each
/// sub-folder of `tree/` and `tree/` itself as whole tree objects.
fn commit_records(library: &Path, records: &[TreeRecord], author: &Author) {
    let blobs = write_blobs(library, records);
    let blobs = records.iter().map(|record| record.id).zip(blobs);

    let repo = open(library);
    let main = repo
        .find_reference("refs/heads/main")
        .unwrap()
        .id()
        .detach();
    let tree_ref = repo
        .find_reference("refs/sharecraft/tree")
        .unwrap()
        .id()
        .detach();
    let root = repo.find_commit(main).unwrap().tree_id().unwrap().detach();
    let dir = repo
        .find_tree(root)
        .unwrap()
        .lookup_entry_by_path("tree")
        .unwrap()
        .expect("the tree has records")
        .object_id();
    let dir: gix::objs::Tree = repo.find_tree(dir).unwrap().decode().unwrap().into();
    let mut shards: BTreeMap<String, gix::objs::Tree> = BTreeMap::new();
    let mut entries = Vec::new();
    for entry in dir.entries {
        if entry.mode.is_tree() && entry.filename.len() == 2 {
            let sub = repo.find_tree(entry.oid).unwrap().decode().unwrap().into();
            shards.insert(entry.filename.to_string(), sub);
        } else {
            entries.push(entry);
        }
    }
    for (id, oid) in blobs {
        let shard = id.simple().to_string()[..2].to_owned();
        shards
            .entry(shard)
            .or_default()
            .entries
            .push(gix::objs::tree::Entry {
                mode: EntryKind::Blob.into(),
                filename: format!("{id}.json").into(),
                oid,
            });
    }
    for (name, mut sub) in shards {
        sub.entries.sort();
        let oid = repo.write_object(&sub).unwrap().detach();
        entries.push(gix::objs::tree::Entry {
            mode: EntryKind::Tree.into(),
            filename: name.into(),
            oid,
        });
    }
    entries.sort();
    let dir = repo
        .write_object(&gix::objs::Tree { entries })
        .unwrap()
        .detach();
    let mut editor = repo.edit_tree(root).unwrap();
    editor.upsert("tree", EntryKind::Tree, dir).unwrap();
    let tree = editor.write().unwrap().detach();
    let signature = gix::actor::Signature {
        name: author.name.as_str().into(),
        email: format!("{}@sharecraft.invalid", author.id).into(),
        time: gix::date::Time::now_local_or_utc(),
    };
    let commit = gix::objs::Commit {
        tree,
        parents: std::iter::once(main).collect(),
        author: signature.clone(),
        committer: signature,
        encoding: None,
        message: format!("Load {} files\n", records.len()).into(),
        extra_headers: Vec::new(),
    };
    let oid = repo.write_object(&commit).unwrap().detach();
    for (name, expected) in [
        ("refs/heads/main", main),
        ("refs/sharecraft/tree", tree_ref),
    ] {
        repo.reference(
            name,
            oid,
            PreviousValue::MustExistAndMatch(Target::Object(expected)),
            "bulk load",
        )
        .unwrap();
    }
}

/// The `after` of a children page that continues after `cursor`, as the API writes it.
fn after(cursor: &Cursor) -> String {
    serde_json::to_vec(cursor)
        .unwrap()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "takes minutes; run with `cargo xtask scale`"]
async fn library_of_100000_files() {
    let mut times = Times::default();
    let w = World::new(true, &mut times).await;
    let small = w.small.as_ref().unwrap();

    // The folder's listing, as Bob, a member: the first page and one from the middle.
    let path = format!("/api/nodes/{}/children?limit=100", w.big.folder.0);
    let (status, page, took) = w.call(true, Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().unwrap().len(), 100);
    assert_eq!(page["items"][0]["name"], file_name(1));
    times.record(
        "listing: first page (100 of 100,000)",
        took,
        Some(LISTING_PAGE),
    );
    let middle = FILES / 2;
    let cursor = Cursor::by_name(1, file_name(middle), w.big.files[middle - 1]);
    let path = format!("{path}&after={}", after(&cursor));
    let (status, page, took) = w.call(true, Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"][0]["name"], file_name(middle + 1));
    assert_eq!(page["items"].as_array().unwrap().len(), 100);
    times.record(
        "listing: middle page (after 50,000)",
        took,
        Some(LISTING_PAGE),
    );

    // Break and restore, at every level, in both libraries.
    for (label, library) in [("large", &w.big), ("small", small)] {
        let file = library.files[library.files.len() / 2];
        w.break_and_restore(&mut times, &format!("{label} library"), library.library)
            .await;
        w.break_and_restore(
            &mut times,
            &format!("{label} library's folder"),
            library.folder,
        )
        .await;
        w.break_and_restore(&mut times, &format!("one file in the {label} folder"), file)
            .await;
    }

    // The explorer and its counts with 50 breaks among the 100,000 files.
    let db = w.server.records_db();
    for file in w.big.files.iter().step_by(FILES / 50) {
        assert!(db.break_inheritance(w.root.id, *file).await.unwrap());
    }
    let (status, page, took) = w
        .call(
            false,
            Method::GET,
            &format!("/api/explorer/{}?limit=100", w.big.library.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().unwrap().len(), 50);
    times.record("explorer: page of 50 breaks", took, Some(EXPLORER));
    let (status, counts, took) = w
        .call(
            false,
            Method::GET,
            &format!("/api/explorer/{}/counts", w.big.library.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{counts}");
    assert!(counts.to_string().contains("50"), "{counts}");
    times.record("explorer: counts with 50 breaks", took, Some(EXPLORER));

    // A rename in the folder: one Git commit.
    let commits = w.commits();
    let file = w.big.files[FILES / 3];
    let (status, body, took) = w
        .call(
            false,
            Method::PATCH,
            &format!("/api/nodes/{}", file.0),
            Some(json!({ "name": "Renamed.txt" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Renamed.txt");
    assert_eq!(w.commits(), commits + 1, "one commit");
    times.record("rename a file in the folder", took, Some(RENAME));

    // The server's start-up: moving the tree records (none to move), the reconcile of
    // 100,000 records with PostgreSQL, the adoption check and the revisions.
    let started = Instant::now();
    server::prepare(config_at(w.server.data_dir.path(), &w.server.db))
        .await
        .unwrap();
    times.record(
        "server start-up (tree reconcile of 100,000+ nodes)",
        started.elapsed(),
        Some(START),
    );

    times.check();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "takes minutes; run with `cargo xtask scale`"]
async fn large_library_break_while_open() {
    let mut times = Times::default();
    let w = World::new(false, &mut times).await;
    let library = &w.big;
    let doc = DocId(library.files[FILES / 2].0);
    let assignments = "select count(*) from assignments";
    let scopes = "select count(*) from nodes where unique_scope";

    // Bob, a member of the site's Members group, edits a file in the folder.
    let mut bob = TestClient::connect_as(&w.server, doc, &w.bob).await;
    assert!(bob.can_edit);
    bob.type_at(0, "before ").await;
    bob.pump_until(|c| c.pending() == 0).await;
    let (assigned, scoped) = (w.count(assignments).await, w.count(scopes).await);

    // The library's inheritance is broken while he types: he keeps editing throughout, with
    // the copy of the site's assignments the library now has.
    let client = w.as_root.clone();
    let url = w
        .server
        .url(&format!("/api/nodes/{}/inheritance", library.library.0));
    let breaking = tokio::spawn(async move {
        let started = Instant::now();
        let response = client
            .post(url)
            .json(&json!({ "inherit": false }))
            .send()
            .await
            .unwrap();
        (response.status(), started.elapsed())
    });
    let end = bob.text().chars().count();
    bob.type_at(end, "during ").await;
    bob.pump_until(|c| c.pending() == 0).await;
    let (status, took) = breaking.await.unwrap();
    assert_eq!(status, StatusCode::NO_CONTENT);
    times.record(
        "break the library with a file open",
        took,
        Some(BREAK_OR_RESTORE),
    );
    let end = bob.text().chars().count();
    bob.type_at(end, "after").await;
    bob.pump_until(|c| c.pending() == 0).await;
    assert!(bob.can_edit && bob.removed.is_none());
    assert_eq!(bob.text(), "before during after");

    // Nothing was done per file: the library became the one new scope, holding a copy of the
    // site's three assignments.
    assert_eq!(w.count(assignments).await, assigned + 3);
    assert_eq!(w.count(scopes).await, scoped + 1);

    // Taking the Members group off the library ends Bob's access, and his session, at once.
    let (status, body, _) = w
        .call(
            false,
            Method::DELETE,
            &format!(
                "/api/nodes/{}/access/group/{}",
                library.library.0, library.members
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    tokio::time::timeout(
        Duration::from_secs(1),
        bob.pump_until(|c| c.removed.is_some()),
    )
    .await
    .expect("not removed within one second");
    assert_eq!(bob.removed, Some(RemovedReason::AccessRevoked));
    let (status, _, _) = w
        .call(true, Method::GET, &format!("/api/nodes/{}", doc.0), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Restoring inheritance gives him back the site's access to every file in the library.
    let (status, body, took) = w
        .call(
            false,
            Method::POST,
            &format!("/api/nodes/{}/inheritance", library.library.0),
            Some(json!({ "inherit": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    times.record(
        "restore the library with a file open",
        took,
        Some(BREAK_OR_RESTORE),
    );
    assert_eq!(w.count(assignments).await, assigned);
    assert_eq!(w.count(scopes).await, scoped);
    let mut again = TestClient::connect_as(&w.server, doc, &w.bob).await;
    assert!(again.can_edit);
    assert_eq!(again.text(), "before during after");
    again.type_at(0, "back ").await;
    again.pump_until(|c| c.pending() == 0).await;
    let (status, shown, _) = w
        .call(true, Method::GET, &format!("/api/nodes/{}", doc.0), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");

    times.check();
}

/// A list of orders filled by the test-only generator (D223), and the tests that need one. They
/// exist only in a build with the `list-generator` feature, which `cargo xtask scale` turns on.
#[cfg(feature = "list-generator")]
mod orders {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};

    use server::lists::generator::{NOT_AN_AMOUNT, STATUSES, order, order_id};

    use crate::common::spawn_server_config;

    use super::*;

    /// A request that must succeed, and its answer and how long it took.
    async fn ask(
        client: &reqwest::Client,
        server: &TestServer,
        path: &str,
        body: Value,
    ) -> (Value, Duration) {
        let (status, answer, took) = call(client, server, Method::POST, path, Some(body)).await;
        assert!(status.is_success(), "{status} {answer}");
        (answer, took)
    }

    /// The most a page of the large list may take.
    const LIST_PAGE: Duration = Duration::from_secs(1);
    /// Items in the large list.
    const ITEMS: u32 = 100_000;
    /// How often each page of the list is read before the timed runs, and then timed.
    const WARM_UPS: usize = 3;
    const RUNS: usize = 15;
    /// The rows of one page, and of one window as the kanban presentation reads them.
    const PAGE: usize = 50;
    const WINDOW: usize = 200;

    /// Items in the huge list, and how often one of them has an amount that is not a number.
    const MILLION: u32 = 1_000_000;
    const BAD_EVERY: u32 = 1000;
    /// The slowest a page or a save may be while the type changes.
    const BYSTANDER: Duration = Duration::from_secs(1);
    /// How deep the pages the second client reads go, in pages.
    const PAGES_DEEP: u64 = 20;
    /// The longest a person may be refused a save as `structure_pending`, the answer while the
    /// list's table is being changed at the start and at the end of the change.
    const PENDING_LONGEST: Duration = Duration::from_secs(10);
    /// Whether the Amount of the list that changes is indexed. A page sorted by a column that has
    /// no index sorts every row of the list, whatever else is going on.
    const INDEXED: bool = true;
    /// How many rounds the second client takes before and after the change, for comparison.
    const QUIET_ROUNDS: usize = 5;
    /// How long the second client waits between its rounds (a page, then a save).
    const SAVE_EVERY: Duration = Duration::from_millis(50);
    /// The longest the change may take before the test gives up on it.
    const GIVE_UP: Duration = Duration::from_secs(3 * 60 * 60);

    /// A list with the fields Title, Status, Supplier, Order date and Amount.
    struct BigList {
        list: Uuid,
        content_type: Uuid,
        title: Uuid,
        status: Uuid,
        supplier: Uuid,
        order_date: Uuid,
        amount: Uuid,
    }

    /// A client like [`client`] that waits `wait` for an answer.
    fn client_waiting(server: &TestServer, user: &TestUser, wait: Duration) -> reqwest::Client {
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_str(&server.origin()).unwrap());
        headers.insert(COOKIE, HeaderValue::from_str(&user.cookie).unwrap());
        reqwest::Client::builder()
            .default_headers(headers)
            .timeout(wait)
            .build()
            .unwrap()
    }

    /// The kind of an Amount that is a number of pounds and pence.
    fn currency() -> Value {
        json!({ "kind": "currency", "code": "GBP", "decimals": 2 })
    }

    /// The kind of an Amount that is any text.
    fn text() -> Value {
        json!({ "kind": "text", "multiline": false, "max_length": 255 })
    }

    impl BigList {
        /// Makes a site, the fields (the Amount of the kind given), their content type and an empty
        /// list of it.
        async fn new(
            client: &reqwest::Client,
            server: &TestServer,
            amount: Value,
            amount_indexed: bool,
        ) -> BigList {
            let (site, _) = ask(client, server, "/api/sites", json!({ "name": "Orders" })).await;
            let choices: Vec<Value> = STATUSES
                .iter()
                .map(|value| json!({ "value": value, "colour": null }))
                .collect();
            let mut fields = Vec::new();
            for (name, kind) in [
                ("Title", text()),
                (
                    "Status",
                    json!({ "kind": "choice", "multiple": false, "choices": choices }),
                ),
                ("Supplier", text()),
                ("Order date", json!({ "kind": "date", "time": false })),
                ("Amount", amount),
            ] {
                let id = Uuid::new_v4();
                let column = json!({
                    "id": id, "name": name, "description": "", "group": "General", "kind": kind
                });
                ask(client, server, "/api/columns", column).await;
                fields.push(id);
            }
            // Only the Amount may be indexed: the one the pages of the big list are sorted by.
            let uses: Vec<Value> = fields
                .iter()
                .enumerate()
                .map(|(place, column)| {
                    json!({
                        "column": column, "required": false, "hidden": false, "default": null,
                        "read_only": false, "indexed": place == 4 && amount_indexed,
                        "unique": false
                    })
                })
                .collect();
            let content_type = Uuid::new_v4();
            let record = json!({
                "id": content_type, "name": "Order", "description": "", "parent": null,
                "fields": uses, "groups": [], "changes": []
            });
            ask(client, server, "/api/types", record).await;
            let (list, _) = ask(
                client,
                server,
                &format!("/api/sites/{}/lists", site["id"].as_str().unwrap()),
                json!({ "name": "Orders", "type": content_type, "description": "" }),
            )
            .await;
            BigList {
                list: node(&list["id"]).0,
                content_type,
                title: fields[0],
                status: fields[1],
                supplier: fields[2],
                order_date: fields[3],
                amount: fields[4],
            }
        }

        /// Fills the list with the generator: every item in one Git commit, then their rows by the
        /// same repair that rebuilds a list from Git. The table is vacuumed and analysed, as
        /// PostgreSQL's autovacuum would soon do, so that it doesn't start in the middle of the
        /// timed runs.
        async fn fill(
            &self,
            client: &reqwest::Client,
            server: &TestServer,
            count: u32,
            bad_every: u32,
            times: &mut Times,
        ) {
            let (status, answer, took) = call(
                client,
                server,
                Method::POST,
                &format!("/api/test/lists/{}/generate", self.list),
                Some(json!({ "count": count, "bad_every": bad_every })),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
            times.record(
                format!("list: {count} items generated (one commit, rows built from Git)"),
                took,
                None,
            );

            let pool = server.db.db.test_pool();
            let table_no: i32 = sqlx::query_scalar("select table_no from lists where id = $1")
                .bind(self.list)
                .fetch_one(pool)
                .await
                .unwrap();
            let table = records::item_table(table_no);
            sqlx::query(sqlx::AssertSqlSafe(format!("vacuum (analyze) {table}")))
                .execute(pool)
                .await
                .unwrap();
        }

        /// Asks the query route for one page. It sends no pins, which servers from before the new
        /// table refuse, so that this test can time those too.
        async fn page(
            &self,
            client: &reqwest::Client,
            server: &TestServer,
            (filters, sort): (&Value, &Value),
            (offset, limit): (usize, usize),
        ) -> (Value, Duration) {
            ask(
                client,
                server,
                &format!("/api/lists/{}/query", self.list),
                json!({
                    "filters": filters, "sort": sort,
                    "offset": offset, "limit": limit, "tz": "Europe/London"
                }),
            )
            .await
        }
    }

    /// The identifiers of an answer's rows.
    fn ids(answer: &Value) -> Vec<Uuid> {
        answer["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| node(&item["id"]).0)
            .collect()
    }

    /// The middle of `runs`, after printing them all in the order they were taken.
    fn median(what: &str, mut runs: Vec<Duration>) -> Duration {
        let shown: Vec<String> = runs
            .iter()
            .map(|run| format!("{:.1}", run.as_secs_f64() * 1000.0))
            .collect();
        println!("scale: {what}: runs in ms: {}", shown.join(" "));
        runs.sort_unstable();
        let middle = runs[runs.len() / 2];
        println!(
            "scale: {what}: median {:.1} ms",
            middle.as_secs_f64() * 1000.0
        );
        middle
    }

    /// A few items, generated by the route: they and their rows are there, every `bad_every`th
    /// has an amount that is not a number, and only an administrator may ask.
    #[tokio::test]
    async fn generator_fills_a_small_list() {
        let mut times = Times::default();
        let server = spawn_server().await;
        let root = server.admin("Root").await;
        let bob = server.user("Bob").await;
        let as_root = client(&server, &root);
        let as_bob = client(&server, &bob);
        let big = BigList::new(&as_root, &server, text(), false).await;

        let path = format!("/api/test/lists/{}/generate", big.list);
        let (status, answer, _) = call(
            &as_bob,
            &server,
            Method::POST,
            &path,
            Some(json!({ "count": 10, "bad_every": 5 })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
        let (status, answer, _) = call(
            &as_root,
            &server,
            Method::POST,
            &path,
            Some(json!({ "count": 0, "bad_every": 0 })),
        )
        .await;
        assert!(status.is_client_error(), "{status} {answer}");

        big.fill(&as_root, &server, 40, 5, &mut times).await;
        let pool = server.db.db.test_pool();
        let table_no: i32 = sqlx::query_scalar("select table_no from lists where id = $1")
            .bind(big.list)
            .fetch_one(pool)
            .await
            .unwrap();
        let table = records::item_table(table_no);
        let rows: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(rows, 40);
        let items = server.store().read_items(big.list).unwrap();
        assert_eq!(items.len(), 40);
        let bad = items
            .iter()
            .filter(|item| item.values[&big.amount.to_string()] == json!(NOT_AN_AMOUNT))
            .count();
        assert_eq!(bad, 8);
        assert!(items.iter().any(|item| item.id == order_id(7)));
    }

    /// A list of 100,000 items, read at the query route: the first and the last page of two
    /// filters and two sort keys.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "takes minutes; run with `cargo xtask scale`"]
    async fn hundred_thousand_items_filter_and_page() {
        let mut times = Times::default();
        let server = spawn_server().await;
        let root = server.admin("Root").await;
        let as_root = client(&server, &root);
        let big = BigList::new(&as_root, &server, currency(), false).await;
        big.fill(&as_root, &server, ITEMS, 0, &mut times).await;

        // Two of the five statuses and one of the two years: a fifth of the list.
        let filters = json!([
            { "column": big.status, "condition": {
                "op": "any_of", "values": ["Open", "Ordered"]
            } },
            { "column": big.order_date, "condition": {
                "op": "between", "from": "2026-01-01", "to": "2026-12-31"
            } }
        ]);
        let sort = json!([
            { "column": big.supplier, "descending": false },
            { "column": big.order_date, "descending": true }
        ]);
        let items = ITEMS as usize;
        let mut expected: Vec<(String, std::cmp::Reverse<(String, Uuid)>)> = (0..items)
            .filter_map(|n| {
                let (status, supplier, date) = order(n);
                (STATUSES[..2].contains(&status) && date.starts_with("2026"))
                    .then(|| (supplier, std::cmp::Reverse((date, order_id(n)))))
            })
            .collect();
        expected.sort_unstable();
        let expected: Vec<Uuid> = expected.into_iter().map(|(_, key)| key.0.1).collect();
        assert_eq!(expected.len(), items / 5);
        let last = expected.len() - PAGE;

        // The two pages take turns, so that whatever else the machine does meets both alike.
        let (mut first_runs, mut last_runs) = (Vec::new(), Vec::new());
        for run in 0..WARM_UPS + RUNS {
            for (offset, runs) in [(0, &mut first_runs), (last, &mut last_runs)] {
                let (answer, took) = big
                    .page(&as_root, &server, (&filters, &sort), (offset, PAGE))
                    .await;
                assert_eq!(answer["total"], expected.len());
                assert_eq!(ids(&answer), expected[offset..offset + PAGE]);
                if run >= WARM_UPS {
                    runs.push(took);
                }
            }
        }
        let first = median("list: first page", first_runs);
        let last = median("list: last page", last_runs);
        times.record(
            "list: first page of 20,000 of 100,000",
            first,
            Some(LIST_PAGE),
        );
        times.record(
            "list: last page of 20,000 of 100,000",
            last,
            Some(LIST_PAGE),
        );

        times.check();
    }

    /// Every item of the same list, one window after the other, as the kanban presentation reads
    /// them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "takes minutes; run with `cargo xtask scale`"]
    async fn hundred_thousand_items_in_windows() {
        let mut times = Times::default();
        let server = spawn_server().await;
        let root = server.admin("Root").await;
        let as_root = client(&server, &root);
        let big = BigList::new(&as_root, &server, currency(), false).await;
        big.fill(&as_root, &server, ITEMS, 0, &mut times).await;

        let none = json!([]);
        let mut seen = HashSet::new();
        let started = Instant::now();
        for offset in (0..ITEMS as usize).step_by(WINDOW) {
            let (answer, _) = big
                .page(&as_root, &server, (&none, &none), (offset, WINDOW))
                .await;
            assert_eq!(answer["total"], ITEMS);
            seen.extend(ids(&answer));
        }
        times.record(
            "list: every item in windows of 200",
            started.elapsed(),
            None,
        );
        assert_eq!(seen.len(), ITEMS as usize);

        times.check();
    }

    /// The columns of a list's type as `GET /api/lists/{id}` gives them now: their ids by name.
    async fn list_fields(
        client: &reqwest::Client,
        server: &TestServer,
        list: Uuid,
    ) -> serde_json::Map<String, Value> {
        let (status, answer, _) = call(
            client,
            server,
            Method::GET,
            &format!("/api/lists/{list}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer["resolved"]["root"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| {
                (
                    field["column"]["name"].as_str().unwrap().to_owned(),
                    field["column"]["id"].clone(),
                )
            })
            .collect()
    }

    /// The slowest of `runs`, after printing them (there must be some).
    fn slowest(what: &str, runs: Vec<Duration>) -> Duration {
        assert!(
            !runs.is_empty(),
            "no {what} were made while the type changed"
        );
        println!("scale: change: {} {what} during the change", runs.len());
        let slowest = runs.iter().max().copied().unwrap();
        median(&format!("change: {what}"), runs);
        slowest
    }

    /// Prints the pages and saves of a quiet time (nothing changing), to compare with the change.
    fn report_quiet(when: &str, seen: Bystander) {
        median(&format!("quiet {when}: pages"), seen.pages);
        median(&format!("quiet {when}: saves"), seen.saves);
    }

    /// What the second client saw while the type changed.
    #[derive(Default)]
    struct Bystander {
        pages: Vec<Duration>,
        /// How long each save took to be answered, whatever the answer.
        saves: Vec<Duration>,
        /// Saves that were refused with `503 structure_pending`: the list's table was being
        /// changed (a column added or dropped), and the save can be tried again.
        pending: usize,
        /// The longest run of such refusals, from the first to the last save after which one
        /// went through.
        longest_pending: Duration,
    }

    /// The second client: until `over`, or for `rounds` rounds, a round of reading one page,
    /// sorted by Amount, a random one of the first `PAGES_DEEP`, and saving one item of it; then a
    /// pause.
    ///
    /// The list is served with the old Amount until the switch and the new one after it, so a
    /// page that is refused as a client error (the old column is gone) is asked again with the
    /// column the list has now.
    async fn bystander(
        client: &reqwest::Client,
        server: &TestServer,
        big: &BigList,
        over: &AtomicBool,
        rounds: usize,
    ) -> Bystander {
        let mut seen = Bystander::default();
        let mut amount = big.amount;
        let (mut turn, mut refused) = (0x5EED_u64, 0);
        let mut refusing_since: Option<Instant> = None;
        while !over.load(Ordering::SeqCst) && seen.pages.len() < rounds {
            turn = turn
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let offset = usize::try_from((turn >> 33) % PAGES_DEEP).unwrap() * PAGE;
            let (status, answer, took) = call(
                client,
                server,
                Method::POST,
                &format!("/api/lists/{}/query", big.list),
                Some(json!({
                    "filters": [], "sort": [{ "column": amount, "descending": false }],
                    "offset": offset, "limit": PAGE, "tz": "Europe/London"
                })),
            )
            .await;
            if status.is_client_error() {
                refused += 1;
                assert!(
                    refused < 50,
                    "the page is refused again and again: {answer}"
                );
                let fields = list_fields(client, server, big.list).await;
                amount = node(&fields["Amount"]).0;
                continue;
            }
            assert!(status.is_success(), "{status} {answer}");
            refused = 0;
            seen.pages.push(took);

            // Save one item of the page that has a good amount: not one that does not convert,
            // whose flag a save could clear.
            let rows = ids(&answer);
            let item = rows[usize::try_from(turn >> 40).unwrap() % rows.len()];
            let path = format!("/api/lists/{}/items/{item}", big.list);
            let (status, current, _) = call(client, server, Method::GET, &path, None).await;
            assert_eq!(status, StatusCode::OK, "{current}");
            let values = &current["item"]["values"];
            let good = current["flags"].as_array().is_some_and(Vec::is_empty)
                && [big.amount, amount]
                    .iter()
                    .all(|column| values[column.to_string()] != json!(NOT_AN_AMOUNT));
            if good {
                let (status, saved, took) = call(
                    client,
                    server,
                    Method::PATCH,
                    &path,
                    Some(json!({
                        "version": current["version"],
                        "values": { (big.title.to_string()): format!("Edited {turn}") },
                    })),
                )
                .await;
                seen.saves.push(took);
                if status == StatusCode::SERVICE_UNAVAILABLE
                    && saved["error"] == "structure_pending"
                {
                    seen.pending += 1;
                    refusing_since.get_or_insert_with(Instant::now);
                } else {
                    assert_eq!(status, StatusCode::OK, "{saved}");
                    if let Some(since) = refusing_since.take() {
                        seen.longest_pending = seen.longest_pending.max(since.elapsed());
                    }
                }
            }
            tokio::time::sleep(SAVE_EVERY).await;
        }
        if let Some(since) = refusing_since {
            seen.longest_pending = seen.longest_pending.max(since.elapsed());
        }
        seen
    }

    /// Waits for the type change of the list to be done, then a little longer, and says so.
    async fn until_done(
        client: &reqwest::Client,
        server: &TestServer,
        new_type: Uuid,
        over: &AtomicBool,
    ) {
        let started = Instant::now();
        loop {
            let (status, now, _) = call(
                client,
                server,
                Method::GET,
                &format!("/api/types/{new_type}/progress"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{now}");
            let list = &now["lists"][0];
            assert_ne!(list["state"], "failed", "the change failed: {now}");
            if now["done"] == 1 && now["of"] == 1 {
                break;
            }
            assert!(started.elapsed() < GIVE_UP, "never finished: {now}");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        // The pages after the switch count too.
        tokio::time::sleep(Duration::from_secs(2)).await;
        over.store(true, Ordering::SeqCst);
    }

    /// A list of `count` items, every `bad_every`th with an amount that is not a number. The
    /// Amount is changed from text to a currency, saved as a new type of the list, and while it
    /// is copied a second client reads deep pages sorted by Amount and saves an item every 50 ms.
    /// Neither takes more than a second; the change ends `done` with exactly the unconverted
    /// items flagged, whose files in Git still have their text.
    async fn text_to_currency_while_paging(server: TestServer, count: u32, bad_every: u32) {
        let started = Instant::now();
        let mut times = Times::default();
        let root = server.admin("Root").await;
        let as_root = client_waiting(&server, &root, GIVE_UP);
        let big = BigList::new(&as_root, &server, text(), INDEXED).await;
        big.fill(&as_root, &server, count, bad_every, &mut times)
            .await;

        // The second client has its own connection and its own account's cookie: the same
        // administrator, as the test is about the server's load and not about who asks.
        let as_second = client_waiting(&server, &root, GIVE_UP);
        // For comparison: the same rounds with nothing changing, before and (below) after.
        let never = AtomicBool::new(false);
        report_quiet(
            "before the change",
            bystander(&as_second, &server, &big, &never, QUIET_ROUNDS).await,
        );

        let change_started = Instant::now();
        let (status, saved, took) = call(
            &as_root,
            &server,
            Method::PUT,
            &format!("/api/lists/{}/structure", big.list),
            Some(json!({
                "type_version": 1,
                "edits": [{ "edit": "change_kind", "column": big.amount, "kind": currency() }],
                "save": { "new_type": { "name": "Orders in pounds" } },
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert!(saved["job"].is_string(), "{saved}");
        times.record("change: save the list's new type", took, None);
        let new_type = Uuid::parse_str(saved["type"]["id"].as_str().unwrap()).unwrap();
        assert_ne!(new_type, big.content_type);

        let over = AtomicBool::new(false);
        let (seen, ()) = tokio::join!(
            bystander(&as_second, &server, &big, &over, usize::MAX),
            until_done(&as_root, &server, new_type, &over),
        );
        let changed_for = change_started.elapsed();
        report_quiet(
            "after the change",
            bystander(&as_second, &server, &big, &never, QUIET_ROUNDS).await,
        );
        times.record(
            "change: copy, indexes and switch, from the save to done",
            changed_for,
            None,
        );
        let (pages, saves) = (seen.pages.len(), seen.saves.len());
        times.record(
            format!("change: slowest of {pages} pages during the change"),
            slowest("pages", seen.pages),
            Some(BYSTANDER),
        );
        times.record(
            format!("change: slowest of {saves} saves during the change"),
            slowest("saves", seen.saves),
            Some(BYSTANDER),
        );
        println!(
            "scale: change: {} saves were refused as structure_pending",
            seen.pending
        );
        times.record(
            "change: longest run of saves refused as structure_pending",
            seen.longest_pending,
            Some(PENDING_LONGEST),
        );

        let pool = server.db.db.test_pool();
        let (state, copied, unconverted, total): (String, i64, i64, i64) = sqlx::query_as(
            "select state, copied, unconverted, total from list_migrations \
             where list_id = $1 order by created_at desc limit 1",
        )
        .bind(big.list)
        .fetch_one(pool)
        .await
        .unwrap();
        println!(
            "scale: change: migration {state}: copied {copied} of {total}, \
             {unconverted} did not convert"
        );
        assert_eq!(state, "done");
        let flagged: i64 = sqlx::query_scalar(
            "select count(*) from list_item_flags where list_id = $1 and reason = 'unconverted'",
        )
        .bind(big.list)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(flagged, i64::from(count / bad_every));
        let (status, list, _) = call(
            &as_root,
            &server,
            Method::GET,
            &format!("/api/lists/{}", big.list),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["flagged"], count / bad_every, "{list}");

        // A flagged item's file in Git was not rewritten.
        let item: Uuid = sqlx::query_scalar(
            "select item_id from list_item_flags where list_id = $1 and reason = 'unconverted' \
             order by item_id limit 1",
        )
        .bind(big.list)
        .fetch_one(pool)
        .await
        .unwrap();
        let record = server.store().read_item(big.list, item).unwrap().unwrap();
        assert_eq!(
            record.values[&big.amount.to_string()],
            json!(NOT_AN_AMOUNT),
            "{record:?}"
        );

        times.record("change: the whole test", started.elapsed(), None);
        times.check();
    }

    /// A million items, every thousandth with an amount that is not a number (check 5).
    ///
    /// The "quiet" lines it prints are the same pages and saves with nothing changing, before and
    /// after: they say how much of a slow answer is the change and how much is the list's own
    /// size (the query route sorts the whole list for every page).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "takes a long while; run with `cargo xtask scale -- million_items_text_to_currency_while_paging`"]
    async fn million_items_text_to_currency_while_paging() {
        text_to_currency_while_paging(spawn_server().await, MILLION, BAD_EVERY).await;
    }

    /// The same at a small size and with small batches, to see the test itself work first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "takes minutes; run with `cargo xtask scale -- small_list_text_to_currency_while_paging`"]
    async fn small_list_text_to_currency_while_paging() {
        let server = spawn_server_config(|c| c.list_migration.copy_batch = 2_000).await;
        text_to_currency_while_paging(server, 30_000, 500).await;
    }
}
/// Without the `list-generator` feature the route that fills a list is not there: it answers
/// like any other path that does not exist.
#[cfg(not(feature = "list-generator"))]
#[tokio::test]
async fn generator_is_absent_without_the_feature() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let as_root = client(&server, &root);
    let (status, answer, _) = call(
        &as_root,
        &server,
        Method::POST,
        &format!("/api/test/lists/{}/generate", Uuid::new_v4()),
        Some(json!({ "count": 1, "bad_every": 0 })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
}
