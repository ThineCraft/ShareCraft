//! Every action in every writable library: a new blank document in a read-and-write S3 or
//! SharePoint library goes through the upload path (staged for the bucket, queued for
//! SharePoint), and a move into, out of or between read-and-write S3 and SharePoint libraries is
//! a copy and then a delete of the original, which stays restorable. A copy that fails deletes
//! nothing, and a read-only library still refuses moves out.
//!
//! Against the fake S3 and the fake Graph only; the servers run no workers, so listings, writes
//! and the SharePoint queue are driven here. Every id and secret here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;

mod common;

use std::time::Duration;

use collab_core::ids::NodeId;
use common::fake_s3::FakeS3;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Config, FakeGraph};
use records::{NewGraphState, NewPendingWrite, NewSource, S3_ENDPOINTS, SourceKind, SourceMode};
use reqwest::{Method, StatusCode};
use revisions::BlobRef;
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::move_fence::{hold_next_delete_for_tests, hold_next_move_for_tests};
use server::sharepoint_queue::send_due;
use server::source_sync::sync_once;
use server::source_write::write_due;
use time::OffsetDateTime;
use uuid::Uuid;

const BUCKET: &str = "moves-bucket-5a1";
const ENDPOINT: &str = "moves-endpoint-2c7";
const KEY_ID: &str = "AKIDMOVESEXAMPLE0042";
const SECRET: &str = "planted-moves-secret-9f3b-qq";
const PREFIX: &str = "team-moves/";

fn key(path: &str) -> String {
    format!("{PREFIX}{path}")
}

fn id_of(answer: &Value) -> NodeId {
    NodeId(answer["id"].as_str().unwrap().parse().unwrap())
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

struct Env {
    server: TestServer,
    s3: FakeS3,
    graph: FakeGraph,
    state: AppState,
    admin: TestUser,
    site: NodeId,
    /// The site's ordinary library.
    ordinary: NodeId,
    /// A read-and-write SharePoint library over the fake drive.
    sharepoint: NodeId,
    drive: String,
    root: String,
}

impl Env {
    async fn new() -> Env {
        let s3 = FakeS3::start().await;
        s3.bucket(BUCKET);
        s3.require_keys(KEY_ID, SECRET);
        let graph = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&graph.graph_base(), &graph.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases.clone());
            config.max_file_bytes = 512 * 1024 * 1024;
        })
        .await;
        let admin = server.admin("Moves admin").await;
        let ordinary = common::Site::library(&server).await;
        let db = server.records_db();
        let site = db.node(ordinary).await.unwrap().unwrap().site;
        let state = server.app_state().await;
        state
            .s3()
            .set_retry_wait_for_tests(Duration::from_millis(5));
        state
            .s3()
            .set_timeouts_for_tests(Duration::from_secs(2), Duration::from_secs(2));
        state
            .graphs()
            .set_retries_for_tests(1, Duration::from_millis(1));
        sqlx::query(
            "insert into settings (key, value, changed_at) values ($1, $2, now()) \
             on conflict (key) do update set value = excluded.value",
        )
        .bind(S3_ENDPOINTS)
        .bind(json!([{
            "name": ENDPOINT,
            "url": s3.origin(),
            "region": "us-east-1",
            "path_style": true,
            "allow": ["127.0.0.0/8"],
        }]))
        .execute(db.test_pool())
        .await
        .unwrap();

        // The SharePoint library: an ordinary library connected to the fake drive.
        let (status, body) = call(
            &server,
            &admin,
            Method::POST,
            &format!("/api/sites/{}/libraries", site.0),
            Some(json!({ "name": "SharePoint files", "kind": "document" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let sharepoint = id_of(&body);
        let drive = graph.add_drive("team", "Documents").unwrap();
        let root = graph.root_id(&drive).unwrap();
        assert!(graph.set_grant_role("team", "write"));
        let tenant = Uuid::new_v4();
        let config = graph.config();
        let (status, body) = call(
            &server,
            &admin,
            Method::PUT,
            &format!("/api/settings/microsoft365/tenants/{tenant}"),
            Some(json!({
                "name": "Fake Org",
                "address": "fake.sharepoint.com",
                "client_id": config.client_id,
                "client_secret": config.secret,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call(
            &server,
            &admin,
            Method::POST,
            "/api/settings/microsoft365/libraries",
            Some(json!({
                "tenant": tenant,
                "address": "https://fake.sharepoint.com/sites/team/Documents",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let approval: Uuid = body["id"].as_str().unwrap().parse().unwrap();
        db.connect_graph_source(
            &NewSource {
                library: sharepoint,
                kind: SourceKind::SharePoint,
                owner: String::new(),
                repo: String::new(),
                branch: String::new(),
                folder: String::new(),
                location: None,
                mode: SourceMode::ReadOnly,
                token: None,
                poll_seconds: 120,
                connected_by: admin.id,
            },
            &NewGraphState {
                approval,
                folder_id: None,
                show_restricted: false,
            },
        )
        .await
        .unwrap();
        db.set_source_mode(sharepoint, SourceMode::ReadWrite)
            .await
            .unwrap();
        Env {
            server,
            s3,
            graph,
            state,
            admin,
            site,
            ordinary,
            sharepoint,
            drive,
            root,
        }
    }

    fn db(&self) -> records::Db {
        self.server.records_db()
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        call(&self.server, &self.admin, method, path, body).await
    }

    /// An S3 library over `prefix`, connected in `mode` and listed once.
    async fn bucket_library(&self, name: &str, prefix: &str, mode: &str) -> NodeId {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/api/sites/{}/libraries/s3", self.site.0),
                Some(json!({
                    "name": name,
                    "endpoint": ENDPOINT,
                    "bucket": BUCKET,
                    "prefix": prefix,
                    "access_key_id": KEY_ID,
                    "secret_access_key": SECRET,
                    "mode": mode,
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let library = id_of(&body);
        self.sync(library).await;
        self.state.sources().take_wake_for_tests(library);
        library
    }

    async fn sync(&self, library: NodeId) {
        sync_once(&self.state, library, OffsetDateTime::now_utc())
            .await
            .unwrap();
    }

    async fn child(&self, parent: NodeId, name: &str) -> NodeId {
        self.db()
            .live_children(parent)
            .await
            .unwrap()
            .into_iter()
            .find(|node| node.name == name)
            .unwrap_or_else(|| panic!("{name} is not there"))
            .id
    }

    async fn names(&self, parent: NodeId) -> Vec<String> {
        let mut names: Vec<String> = self
            .db()
            .live_children(parent)
            .await
            .unwrap()
            .into_iter()
            .map(|node| node.name)
            .collect();
        names.sort();
        names
    }

    async fn deleted(&self, node: NodeId) -> bool {
        self.db().node(node).await.unwrap().unwrap().deleted
    }

    async fn upload(&self, parent: NodeId, name: &str, bytes: &[u8]) -> NodeId {
        let response = self
            .server
            .http(Some(&self.admin))
            .post(self.server.url("/api/docs/upload"))
            .query(&[("parent", parent.0.to_string()), ("name", name.to_owned())])
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap();
        let (status, body) = answer(response).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        id_of(&body)
    }

    async fn folder(&self, parent: NodeId, name: &str) -> NodeId {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/api/nodes/{}/children", parent.0),
                Some(json!({ "kind": "folder", "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        id_of(&body)
    }

    async fn content(&self, node: NodeId) -> Vec<u8> {
        let response = self
            .server
            .http(Some(&self.admin))
            .get(self.server.url(&format!("/api/docs/{}/content", node.0)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.bytes().await.unwrap().to_vec()
    }

    async fn blank(&self, parent: NodeId, name: &str, editor: &str) -> (StatusCode, Value) {
        self.call(
            Method::POST,
            "/api/docs",
            Some(json!({ "parent": parent.0.to_string(), "name": name, "editor": editor })),
        )
        .await
    }

    async fn move_to(&self, node: NodeId, parent: NodeId) -> (StatusCode, Value) {
        self.call(
            Method::PATCH,
            &format!("/api/nodes/{}", node.0),
            Some(json!({ "parent": parent.0.to_string() })),
        )
        .await
    }

    async fn bulk_move(&self, items: &[NodeId], parent: NodeId) -> Value {
        let items: Vec<String> = items.iter().map(|id| id.0.to_string()).collect();
        let (status, body) = self
            .call(
                Method::POST,
                "/api/bulk",
                Some(json!({ "op": "move", "items": items, "parent": parent.0.to_string() })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Runs the S3 write worker once, as it would run a minute from now.
    async fn write(&self) -> usize {
        write_due(
            &self.state,
            OffsetDateTime::now_utc() + time::Duration::minutes(1),
        )
        .await
    }

    /// Sends the SharePoint queue until nothing more goes.
    async fn drain(&self) -> usize {
        let later = OffsetDateTime::now_utc() + time::Duration::seconds(60);
        let mut acted = 0;
        for _ in 0..20 {
            let now = send_due(&self.state, later).await;
            if now == 0 {
                break;
            }
            acted += now;
        }
        acted
    }

    async fn queue_len(&self) -> usize {
        self.db()
            .sharepoint_queue(self.sharepoint)
            .await
            .unwrap()
            .len()
    }

    fn object(&self, path: &str) -> Option<Vec<u8>> {
        self.s3
            .object(BUCKET, &key(path))
            .map(|stored| stored.bytes)
    }

    /// Runs `sql` against the test database (a fault planted for one test).
    async fn sql(&self, sql: &'static str) {
        sqlx::raw_sql(sql)
            .execute(self.db().test_pool())
            .await
            .unwrap();
    }

    /// Starts a move of `node` into `parent` in the background; its answer.
    fn spawn_move(
        &self,
        node: NodeId,
        parent: NodeId,
    ) -> tokio::task::JoinHandle<(StatusCode, Value)> {
        let request = self
            .server
            .http(Some(&self.admin))
            .patch(self.server.url(&format!("/api/nodes/{}", node.0)))
            .json(&json!({ "parent": parent.0.to_string() }));
        tokio::spawn(async move { answer(request.send().await.unwrap()).await })
    }
}

/// Waits for `notify`, at most five seconds.
async fn reached(notify: &tokio::sync::Notify) {
    tokio::time::timeout(Duration::from_secs(5), notify.notified())
        .await
        .expect("the move did not reach its pause");
}

async fn call(
    server: &TestServer,
    user: &TestUser,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = server.http(Some(user)).request(method, server.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    answer(request.send().await.unwrap()).await
}

fn assert_error(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!(answer.0, status, "{}", answer.1);
    assert_eq!(answer.1["error"], code, "{}", answer.1);
}

// ---- new blank documents ----

#[tokio::test]
async fn a_blank_document_in_a_writable_bucket_is_staged_and_written() {
    let env = Env::new().await;
    let library = env.bucket_library("Blank", PREFIX, "read_write").await;

    let (status, body) = env.blank(library, "Plan.docx", "wordcraft").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], "Plan.docx");
    assert_eq!(body["editor"], "wordcraft");
    assert_eq!(body["saving"], true);
    let doc = id_of(&body);
    assert_eq!(env.child(library, "Plan.docx").await, doc);
    let pending = env.db().pending_write(doc).await.unwrap().expect("staged");
    assert_eq!(pending.path, "Plan.docx");
    assert_eq!(pending.blob.size, 0);
    // The upload's event, as for any upload.
    let created = env
        .db()
        .events_of_kind("document.created")
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.detail["name"] == "Plan.docx")
        .expect("document.created");
    assert_eq!(created.detail["uploaded"], true);

    assert_eq!(env.write().await, 1);
    assert_eq!(env.object("Plan.docx").unwrap(), b"");
    assert!(env.db().pending_write(doc).await.unwrap().is_none());

    // A taken name is refused as an upload's is; a text document and a name without the
    // editor's extension are refused.
    let taken = env.blank(library, "Plan.docx", "wordcraft").await;
    assert_error(&taken, StatusCode::CONFLICT, "name_taken");
    assert_eq!(taken.1["suggested"], "Plan (2).docx");
    let text = env.blank(library, "Notes", "text").await;
    assert_error(&text, StatusCode::BAD_REQUEST, "upload_required");
    let wrong = env.blank(library, "Sheet", "gridcraft").await;
    assert_error(&wrong, StatusCode::BAD_REQUEST, "wrong_extension");
    assert_eq!(env.names(library).await, ["Plan.docx"]);

    // A new PDF is not empty: the bucket gets the blank page.
    let (status, body) = env.blank(library, "Page.pdf", "pdfcraft").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(env.write().await, 1);
    let page = env.object("Page.pdf").unwrap();
    assert!(page.starts_with(b"%PDF-") && page.ends_with(b"%%EOF\n"));
}

#[tokio::test]
async fn a_blank_document_in_read_write_sharepoint_is_queued_and_sent() {
    let env = Env::new().await;
    env.sync(env.sharepoint).await;
    let writes = env.graph.writes();

    let (status, body) = env.blank(env.sharepoint, "Budget.xlsx", "gridcraft").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["editor"], "gridcraft");
    let doc = id_of(&body);
    assert_eq!(env.child(env.sharepoint, "Budget.xlsx").await, doc);
    // Queued, nothing sent in the request.
    assert!(env.queue_len().await >= 1);
    assert_eq!(env.graph.writes(), writes);

    env.drain().await;
    let id = env
        .graph
        .child(&env.drive, &env.root, "Budget.xlsx")
        .expect("made in SharePoint");
    assert_eq!(env.graph.content(&env.drive, &id).unwrap(), b"");
    assert_eq!(env.queue_len().await, 0);
}

#[tokio::test]
async fn a_blank_document_in_a_read_only_library_is_refused() {
    let env = Env::new().await;
    let read_only = env
        .bucket_library("Read only", "team-ro/", "read_only")
        .await;
    let refused = env.blank(read_only, "Plan.docx", "wordcraft").await;
    assert_error(&refused, StatusCode::CONFLICT, "source_read_only");
    assert!(env.names(read_only).await.is_empty());

    env.db()
        .set_source_mode(env.sharepoint, SourceMode::ReadOnly)
        .await
        .unwrap();
    let refused = env.blank(env.sharepoint, "Plan.docx", "wordcraft").await;
    assert_error(&refused, StatusCode::CONFLICT, "source_read_only");
    assert_eq!(env.queue_len().await, 0);
}

// ---- moves between libraries ----

#[tokio::test]
async fn moving_ordinary_items_into_a_bucket_copies_then_deletes() {
    let env = Env::new().await;
    let library = env.bucket_library("Into", PREFIX, "read_write").await;
    let file = env.upload(env.ordinary, "plain.txt", b"plain words").await;

    let (status, body) = env.move_to(file, library).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let moved = id_of(&body);
    assert_ne!(moved, file, "the moved item is the copy");
    assert_eq!(body["name"], "plain.txt");
    assert_eq!(body["parent"], library.0.to_string());
    assert_eq!(env.child(library, "plain.txt").await, moved);
    // The original is in the recycle bin, restorable.
    assert!(env.deleted(file).await);
    assert!(env.names(env.ordinary).await.is_empty());
    assert_eq!(env.write().await, 1);
    assert_eq!(env.object("plain.txt").unwrap(), b"plain words");

    // A folder in bulk.
    let plans = env.folder(env.ordinary, "plans").await;
    env.upload(plans, "p.txt", b"plan p").await;
    let body = env.bulk_move(&[plans], library).await;
    assert_eq!(body[0]["ok"], true, "{body}");
    let top = NodeId(body[0]["new_id"].as_str().unwrap().parse().unwrap());
    assert_eq!(env.child(library, "plans").await, top);
    assert!(env.deleted(plans).await);
    env.write().await;
    assert_eq!(env.object("plans/p.txt").unwrap(), b"plan p");
}

#[tokio::test]
async fn moving_a_bucket_file_out_holds_the_original() {
    let env = Env::new().await;
    env.s3.put(BUCKET, &key("docs/a.txt"), b"alpha");
    env.s3.put(BUCKET, &key("docs/b.txt"), b"bravo");
    let library = env.bucket_library("Out", PREFIX, "read_write").await;
    let docs = env.child(library, "docs").await;
    let a = env.child(docs, "a.txt").await;
    let b = env.child(docs, "b.txt").await;

    let (status, body) = env.move_to(a, env.ordinary).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let moved = id_of(&body);
    assert_eq!(env.content(moved).await, b"alpha");
    assert!(env.db().source_item_of(moved).await.unwrap().is_none());
    // The original went to the library's holding folder and the recycle bin.
    assert!(env.object("docs/a.txt").is_none());
    assert!(env.deleted(a).await);
    assert!(env.db().held(a).await.unwrap().is_some());

    let body = env.bulk_move(&[b], env.ordinary).await;
    assert_eq!(body[0]["ok"], true, "{body}");
    let moved = NodeId(body[0]["new_id"].as_str().unwrap().parse().unwrap());
    assert_eq!(env.content(moved).await, b"bravo");
    assert!(env.object("docs/b.txt").is_none());
    assert_eq!(env.names(env.ordinary).await, ["a.txt", "b.txt"]);
}

#[tokio::test]
async fn moving_into_read_write_sharepoint_queues_the_copy_then_deletes() {
    let env = Env::new().await;
    env.sync(env.sharepoint).await;
    let file = env.upload(env.ordinary, "memo.txt", b"memo bytes").await;

    let (status, body) = env.move_to(file, env.sharepoint).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let moved = id_of(&body);
    assert_eq!(env.child(env.sharepoint, "memo.txt").await, moved);
    assert!(env.deleted(file).await);
    assert!(env.queue_len().await >= 1, "queued, not sent");

    env.drain().await;
    let id = env
        .graph
        .child(&env.drive, &env.root, "memo.txt")
        .expect("sent to SharePoint");
    assert_eq!(env.graph.content(&env.drive, &id).unwrap(), b"memo bytes");
    assert_eq!(env.queue_len().await, 0);
}

#[tokio::test]
async fn moving_out_of_read_write_sharepoint_keeps_the_bytes_and_deletes_there() {
    let env = Env::new().await;
    let id = env
        .graph
        .add_file(&env.drive, &env.root, "far.txt", b"far bytes")
        .unwrap();
    let src = env.graph.add_folder(&env.drive, &env.root, "src").unwrap();
    env.graph
        .add_file(&env.drive, &src, "in.txt", b"inside")
        .unwrap();
    env.sync(env.sharepoint).await;
    let far = env.child(env.sharepoint, "far.txt").await;
    let folder = env.child(env.sharepoint, "src").await;

    let (status, body) = env.move_to(far, env.ordinary).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let moved = id_of(&body);
    assert_eq!(env.content(moved).await, b"far bytes");
    assert!(env.deleted(far).await);

    let body = env.bulk_move(&[folder], env.ordinary).await;
    assert_eq!(body[0]["ok"], true, "{body}");
    let top = NodeId(body[0]["new_id"].as_str().unwrap().parse().unwrap());
    let inside = env.child(top, "in.txt").await;
    assert_eq!(env.content(inside).await, b"inside");
    assert!(env.deleted(folder).await);

    env.drain().await;
    assert!(env.graph.child(&env.drive, &env.root, "far.txt").is_none());
    assert!(env.graph.child(&env.drive, &env.root, "src").is_none());
    assert!(env.graph.recycle_bin(&env.drive).contains(&id));
    assert_eq!(env.queue_len().await, 0);
}

#[tokio::test]
async fn moving_between_a_bucket_and_sharepoint_works_both_ways() {
    let env = Env::new().await;
    env.s3.put(BUCKET, &key("s3.txt"), b"from the bucket");
    env.graph
        .add_file(&env.drive, &env.root, "sp.txt", b"from sharepoint")
        .unwrap();
    let library = env.bucket_library("Both", PREFIX, "read_write").await;
    env.sync(env.sharepoint).await;
    let s3_file = env.child(library, "s3.txt").await;
    let sp_file = env.child(env.sharepoint, "sp.txt").await;

    let (status, body) = env.move_to(s3_file, env.sharepoint).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(env.object("s3.txt").is_none());
    let (status, body) = env.move_to(sp_file, library).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(env.deleted(s3_file).await);
    assert!(env.deleted(sp_file).await);

    env.drain().await;
    env.write().await;
    let id = env
        .graph
        .child(&env.drive, &env.root, "s3.txt")
        .expect("sent to SharePoint");
    assert_eq!(
        env.graph.content(&env.drive, &id).unwrap(),
        b"from the bucket"
    );
    assert!(env.graph.child(&env.drive, &env.root, "sp.txt").is_none());
    assert_eq!(env.object("sp.txt").unwrap(), b"from sharepoint");
}

#[tokio::test]
async fn a_copy_that_fails_deletes_nothing() {
    let env = Env::new().await;
    env.s3.put(BUCKET, &key("plain.txt"), b"already there");
    let library = env.bucket_library("Taken", PREFIX, "read_write").await;
    let file = env.upload(env.ordinary, "plain.txt", b"mine").await;

    let refused = env.move_to(file, library).await;
    assert_error(&refused, StatusCode::CONFLICT, "name_taken");
    let body = env.bulk_move(&[file], library).await;
    assert_eq!(body[0]["ok"], false, "{body}");
    assert_eq!(body[0]["error"], "name_taken", "{body}");

    assert!(!env.deleted(file).await);
    assert_eq!(env.content(file).await, b"mine");
    assert_eq!(env.names(library).await, ["plain.txt"]);
    assert_eq!(env.write().await, 0);
    assert_eq!(env.object("plain.txt").unwrap(), b"already there");
}

#[tokio::test]
async fn moving_out_of_a_read_only_library_is_refused() {
    let env = Env::new().await;
    env.s3.put(BUCKET, &key("docs/a.txt"), b"alpha");
    let library = env.bucket_library("Read only", PREFIX, "read_only").await;
    let docs = env.child(library, "docs").await;
    let file = env.child(docs, "a.txt").await;

    let refused = env.move_to(file, env.ordinary).await;
    assert_error(&refused, StatusCode::CONFLICT, "source_read_only");
    let body = env.bulk_move(&[docs], env.sharepoint).await;
    assert_eq!(body[0]["ok"], false, "{body}");
    assert_eq!(body[0]["error"], "source_read_only", "{body}");

    assert!(!env.deleted(file).await);
    assert!(env.names(env.ordinary).await.is_empty());
    assert_eq!(env.object("docs/a.txt").unwrap(), b"alpha");
    assert_eq!(env.queue_len().await, 0);
}

// ---- the fence and the rollbacks ----

#[tokio::test]
async fn a_move_waits_while_a_file_in_it_is_saving_or_has_unsaved_live_edits() {
    let env = Env::new().await;
    env.sync(env.sharepoint).await;
    let library = env.bucket_library("Busy", PREFIX, "read_write").await;

    // A SharePoint file whose save waits in the queue.
    let (status, body) = env.blank(env.sharepoint, "Budget.xlsx", "gridcraft").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let saving = id_of(&body);
    let queued = env.queue_len().await;
    let refused = env.move_to(saving, env.ordinary).await;
    assert_error(&refused, StatusCode::CONFLICT, "move_item_busy");
    assert!(refused.1["message"].as_str().unwrap().contains("saved"));
    assert!(!env.deleted(saving).await);
    assert!(env.names(env.ordinary).await.is_empty());
    assert_eq!(env.queue_len().await, queued);

    // An ordinary file inside a folder, with live edits after its last saved checkpoint.
    let plans = env.folder(env.ordinary, "plans").await;
    let live = env.upload(plans, "live.txt", b"live words").await;
    sqlx::query("insert into live_logs (document_id, head, format) values ($1, 3, 'test')")
        .bind(live.0)
        .execute(env.db().test_pool())
        .await
        .unwrap();
    let body = env.bulk_move(&[plans], library).await;
    assert_eq!(body[0]["ok"], false, "{body}");
    assert_eq!(body[0]["error"], "move_item_busy", "{body}");
    assert!(!env.deleted(plans).await);
    assert!(!env.deleted(live).await);
    assert!(env.names(library).await.is_empty());
    assert_eq!(env.write().await, 0);
    assert!(env.object("plans/").is_none());
}

#[tokio::test]
async fn a_change_between_the_copy_and_the_delete_keeps_the_original_and_takes_the_copy_back() {
    let env = Env::new().await;
    env.sync(env.sharepoint).await;
    let library = env.bucket_library("Fenced", PREFIX, "read_write").await;

    // Into SharePoint: a file is added inside the folder after it was copied.
    let plans = env.folder(env.ordinary, "plans").await;
    env.upload(plans, "p.txt", b"plan p").await;
    let (at, go) = hold_next_move_for_tests(plans);
    let moving = env.spawn_move(plans, env.sharepoint);
    reached(&at).await;
    assert_eq!(
        env.names(env.sharepoint).await,
        ["plans"],
        "the copy is made"
    );
    env.upload(plans, "late.txt", b"late words").await;
    go.notify_one();
    let refused = moving.await.unwrap();
    assert_error(&refused, StatusCode::CONFLICT, "move_item_changed");
    assert!(
        refused.1["message"]
            .as_str()
            .unwrap()
            .contains("changed while it was being moved")
    );
    assert!(!env.deleted(plans).await);
    assert_eq!(env.names(plans).await, ["late.txt", "p.txt"]);
    assert!(env.names(env.sharepoint).await.is_empty());
    assert_eq!(env.queue_len().await, 0, "the copy's creates are withdrawn");

    // Into a bucket: the copied file is saved again after it was copied.
    let notes = env.folder(env.ordinary, "notes").await;
    let note = env.upload(notes, "n.txt", b"first").await;
    let (at, go) = hold_next_move_for_tests(notes);
    let moving = env.spawn_move(notes, library);
    reached(&at).await;
    assert_eq!(env.names(library).await, ["notes"], "the copy is made");
    assert!(
        env.object("notes/").is_some(),
        "its folder marker is written"
    );
    sqlx::query("update documents set revised_at = now() + interval '1 second' where id = $1")
        .bind(note.0)
        .execute(env.db().test_pool())
        .await
        .unwrap();
    go.notify_one();
    let refused = moving.await.unwrap();
    assert_error(&refused, StatusCode::CONFLICT, "move_item_changed");
    assert!(!env.deleted(notes).await);
    assert!(!env.deleted(note).await);
    assert!(env.names(library).await.is_empty());
    assert!(
        env.object("notes/").is_none(),
        "its folder marker is deleted"
    );
    assert_eq!(env.write().await, 0, "its staged file is withdrawn");
    assert!(env.object("notes/n.txt").is_none());

    // Unchanged, the same move goes through.
    let (status, body) = env.move_to(notes, library).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(env.deleted(notes).await);
}

#[tokio::test]
async fn a_sharepoint_delete_that_cannot_be_queued_fails_the_move_and_keeps_the_original() {
    let env = Env::new().await;
    env.graph
        .add_file(&env.drive, &env.root, "kept.txt", b"kept bytes")
        .unwrap();
    env.sync(env.sharepoint).await;
    let kept = env.child(env.sharepoint, "kept.txt").await;
    env.sql(
        "create function refuse_sharepoint_delete() returns trigger language plpgsql as $$ \
         begin if new.kind = 'delete' then raise exception 'queue refused'; end if; \
         return new; end $$; \
         create trigger refuse_sharepoint_delete before insert on source_ops \
         for each row execute function refuse_sharepoint_delete();",
    )
    .await;

    let refused = env.move_to(kept, env.ordinary).await;
    assert!(!refused.0.is_success(), "{}", refused.1);
    assert!(!env.deleted(kept).await, "the original is back");
    assert!(
        env.names(env.ordinary).await.is_empty(),
        "the copy is taken back"
    );
    assert_eq!(env.queue_len().await, 0);
    env.drain().await;
    assert!(env.graph.child(&env.drive, &env.root, "kept.txt").is_some());

    // A plain delete is refused the same way.
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", kept.0), None)
        .await;
    assert!(!status.is_success(), "{body}");
    assert!(!env.deleted(kept).await);

    // Once the queue takes it, the move goes through.
    env.sql(
        "drop trigger refuse_sharepoint_delete on source_ops; \
         drop function refuse_sharepoint_delete();",
    )
    .await;
    let (status, body) = env.move_to(kept, env.ordinary).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(env.deleted(kept).await);
    assert_eq!(env.names(env.ordinary).await, ["kept.txt"]);
    env.drain().await;
    assert!(env.graph.child(&env.drive, &env.root, "kept.txt").is_none());
}

#[tokio::test]
async fn a_sharepoint_file_of_unknown_size_cannot_push_a_site_over_its_quota() {
    let env = Env::new().await;
    let id = env
        .graph
        .add_file(&env.drive, &env.root, "big.bin", b"small")
        .unwrap();
    env.sync(env.sharepoint).await;
    let big = env.child(env.sharepoint, "big.bin").await;
    // It grew in SharePoint since it was listed: the size ShareCraft knows says nothing of it.
    assert!(env.graph.set_content(&env.drive, &id, &[7u8; 4096]));
    env.db()
        .set_site_quota(env.admin.id, env.site, Some(1024))
        .await
        .unwrap();

    let refused = env.move_to(big, env.ordinary).await;
    assert_error(&refused, StatusCode::INSUFFICIENT_STORAGE, "quota_exceeded");
    assert!(!env.deleted(big).await);
    assert!(env.names(env.ordinary).await.is_empty());

    // A plain copy is refused the same way.
    let (status, body) = env
        .call(
            Method::POST,
            &format!("/api/nodes/{}/copy", big.0),
            Some(json!({ "parent": env.ordinary.0.to_string() })),
        )
        .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{body}");
    assert!(env.names(env.ordinary).await.is_empty());
}

#[tokio::test]
async fn a_folder_copy_failing_on_its_second_child_leaves_nothing_behind() {
    let env = Env::new().await;
    env.sync(env.sharepoint).await;
    let library = env.bucket_library("Partial", PREFIX, "read_write").await;
    let two = env.folder(env.ordinary, "two").await;
    env.upload(two, "a.txt", b"first child").await;
    env.upload(two, "b.txt", b"second child").await;
    // The second child's save is refused, in a bucket and in SharePoint alike.
    env.sql(
        "create function refuse_second_child() returns trigger language plpgsql as $$ \
         begin if new.path like '%b.txt' then raise exception 'refused'; end if; \
         return new; end $$; \
         create trigger refuse_second_child before insert on source_writes \
         for each row execute function refuse_second_child();",
    )
    .await;

    let refused = env.move_to(two, env.sharepoint).await;
    assert!(!refused.0.is_success(), "{}", refused.1);
    assert!(!env.deleted(two).await);
    assert!(env.names(env.sharepoint).await.is_empty());
    assert_eq!(env.queue_len().await, 0);

    let refused = env.move_to(two, library).await;
    assert!(!refused.0.is_success(), "{}", refused.1);
    assert!(!env.deleted(two).await);
    assert!(env.names(library).await.is_empty());
    assert!(env.object("two/").is_none());
    assert_eq!(env.write().await, 0);

    // A plain copy into SharePoint takes back what it made too.
    let (status, body) = env
        .call(
            Method::POST,
            &format!("/api/nodes/{}/copy", two.0),
            Some(json!({ "parent": env.sharepoint.0.to_string() })),
        )
        .await;
    assert!(!status.is_success(), "{body}");
    assert!(env.names(env.sharepoint).await.is_empty());
    assert_eq!(env.queue_len().await, 0);

    // With the fault gone, a retry finds its name free.
    env.sql(
        "drop trigger refuse_second_child on source_writes; \
         drop function refuse_second_child();",
    )
    .await;
    let (status, body) = env.move_to(two, env.sharepoint).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let top = id_of(&body);
    assert_eq!(env.names(top).await, ["a.txt", "b.txt"]);
    assert!(env.deleted(two).await);
}

/// Stages a save of `node` in `library` with `blob`, as an editor's save would; its revision.
async fn stage(env: &Env, node: NodeId, library: NodeId, path: &str, blob: BlobRef) -> String {
    env.db()
        .stage_write(&NewPendingWrite {
            node,
            library,
            path,
            blob,
            base_tag: None,
            seen_revision: None,
            by: env.admin.id,
            flush: true,
            room: false,
            now: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_sharepoint_save_staged_after_the_fence_keeps_the_original_and_its_save() {
    let env = Env::new().await;
    env.graph
        .add_file(&env.drive, &env.root, "kept.txt", b"kept bytes")
        .unwrap();
    env.sync(env.sharepoint).await;
    let kept = env.child(env.sharepoint, "kept.txt").await;
    // Content held in the cache, to save with.
    let (status, body) = env.blank(env.sharepoint, "Other.docx", "wordcraft").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let blob = env
        .db()
        .pending_write(id_of(&body))
        .await
        .unwrap()
        .unwrap()
        .blob;

    // The marks were compared under the lock; a save comes in before the queue is replaced.
    let (at, go) = hold_next_delete_for_tests(kept);
    let moving = env.spawn_move(kept, env.ordinary);
    reached(&at).await;
    let revision = stage(&env, kept, env.sharepoint, "kept.txt", blob).await;
    go.notify_one();
    let refused = moving.await.unwrap();
    assert_error(&refused, StatusCode::CONFLICT, "move_item_changed");
    assert!(!env.deleted(kept).await, "the original is back");
    let pending = env.db().pending_write(kept).await.unwrap().expect("kept");
    assert_eq!(pending.revision, revision, "the save is kept");
    assert!(
        env.names(env.ordinary).await.is_empty(),
        "the copy is taken back"
    );
}

#[tokio::test]
async fn a_rollback_keeps_a_copy_edited_where_it_went() {
    let env = Env::new().await;
    env.sync(env.sharepoint).await;
    let draft = env.upload(env.ordinary, "draft.txt", b"draft words").await;

    let (at, go) = hold_next_move_for_tests(draft);
    let moving = env.spawn_move(draft, env.sharepoint);
    reached(&at).await;
    let copy = env.child(env.sharepoint, "draft.txt").await;
    // The copy is saved again where it went, and the original changes, so its delete fails.
    let blob = env
        .db()
        .pending_write(copy)
        .await
        .unwrap()
        .expect("the copy's save waits")
        .blob;
    let revision = stage(&env, copy, env.sharepoint, "draft.txt", blob).await;
    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", draft.0),
            Some(json!({ "name": "draft 2.txt" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    go.notify_one();
    let refused = moving.await.unwrap();
    assert_error(&refused, StatusCode::CONFLICT, "move_copy_kept");
    assert_eq!(refused.1["reason"], "move_item_changed", "{}", refused.1);
    assert!(
        refused.1["message"]
            .as_str()
            .unwrap()
            .contains("both are kept")
    );
    assert!(!env.deleted(draft).await, "the original is kept");
    assert!(!env.deleted(copy).await, "the edited copy is kept");
    let pending = env.db().pending_write(copy).await.unwrap().expect("kept");
    assert_eq!(pending.revision, revision, "its edit is kept");
    env.drain().await;
    let id = env
        .graph
        .child(&env.drive, &env.root, "draft.txt")
        .expect("the copy is sent");
    assert!(env.graph.content(&env.drive, &id).is_some());
}

#[tokio::test]
async fn a_copy_by_someone_who_may_add_but_not_delete_is_taken_back_when_it_fails() {
    let env = Env::new().await;
    env.sync(env.sharepoint).await;
    let (status, body) = env
        .call(
            Method::POST,
            "/api/roles",
            Some(json!({ "name": "Adder", "perms": ["view", "add"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let adder_role = body["id"].as_str().unwrap().to_owned();
    let adder = env.server.user("Adder").await;
    for (node, role) in [
        (env.ordinary, "viewer"),
        (env.sharepoint, adder_role.as_str()),
    ] {
        let (status, body) = env
            .call(
                Method::PUT,
                &format!("/api/nodes/{}/access", node.0),
                Some(json!({ "email": adder.email, "role": role })),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    let two = env.folder(env.ordinary, "two").await;
    env.upload(two, "a.txt", b"first child").await;
    env.upload(two, "b.txt", b"second child").await;
    env.sql(
        "create function refuse_second_copy() returns trigger language plpgsql as $$ \
         begin if new.path like '%b.txt' then raise exception 'refused'; end if; \
         return new; end $$; \
         create trigger refuse_second_copy before insert on source_writes \
         for each row execute function refuse_second_copy();",
    )
    .await;

    let (status, body) = call(
        &env.server,
        &adder,
        Method::POST,
        &format!("/api/nodes/{}/copy", two.0),
        Some(json!({ "parent": env.sharepoint.0.to_string() })),
    )
    .await;
    assert!(!status.is_success(), "{body}");
    assert_ne!(body["error"], "forbidden", "{body}");
    assert!(
        env.names(env.sharepoint).await.is_empty(),
        "nothing is left"
    );
    assert_eq!(env.queue_len().await, 0);
    // Taken back as the server, for the one who copied.
    let purged = env
        .db()
        .events_of_kind("node.purged")
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.detail["rollback"] == true)
        .expect("a rollback event");
    assert_eq!(purged.detail["for"], adder.id.0.to_string());
    assert_eq!(purged.detail["name"], "two");
}
