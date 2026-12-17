//! The sync interface on connected libraries (design 5.5, D258 to D260): a bucket or a file
//! share holds the files, so a library says it is read on demand and how big it is, an item the
//! source cannot supply says why, a checksum is absent until the content store has read the
//! file, and a write is answered as soon as it is queued.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use collab_core::ids::NodeId;
use common::fake_s3::FakeS3;
use common::fake_share::FakeShare;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use records::{
    NewSource, Principal, S3_ENDPOINTS, SHARE_ROOTS, SourceKind, SourceMode, pkce_challenge,
};
use reqwest::header::CONTENT_RANGE;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::source_sync::sync_once;
use server::source_write::write_due;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

const REDIRECT: &str = "http://127.0.0.1:50321/";
const BUCKET: &str = "sync-bucket-6d2";
const ENDPOINT: &str = "sync-endpoint-9f4";
const KEY_ID: &str = "AKIDSYNCSOURCES00771";
const SECRET: &str = "planted-sync-secret-8e1a-qq";

#[cfg(windows)]
const ROOT: &str = r"C:\approved";
#[cfg(not(windows))]
const ROOT: &str = "/approved";

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A server whose site has a person, Dev, who owns it, and whose key DriveCraft uses.
struct Env {
    server: TestServer,
    state: AppState,
    admin: TestUser,
    site: NodeId,
    key: String,
    /// Every answer body the sync interface gave, to be searched for secrets.
    answers: Arc<Mutex<Vec<String>>>,
}

impl Env {
    async fn new() -> Env {
        let server = spawn_server_config_without_workers(|config| {
            config.max_file_bytes = 512 * 1024 * 1024;
        })
        .await;
        let admin = server.admin("Source admin").await;
        let dev = server.user("Dev").await;
        let harness = common::Site::library(&server).await;
        let db = server.records_db();
        let site = db.node(harness).await.unwrap().unwrap().site;
        db.set_node_access(admin.id, site, Principal::User(dev.id), Some("owner"))
            .await
            .unwrap();
        let state = server.app_state().await;
        let verifier = format!("verifier-{}", Uuid::new_v4().simple());
        let code = db
            .add_device_code(dev.id, "Test PC", &pkce_challenge(&verifier), REDIRECT)
            .await
            .unwrap();
        let answer = reqwest::Client::new()
            .post(server.url("/api/sync/v1/keys"))
            .json(&json!({ "code": code, "verifier": verifier }))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        let key = answer.json::<Value>().await.unwrap()["key"]
            .as_str()
            .unwrap()
            .to_owned();
        Env {
            server,
            state,
            admin,
            site,
            key,
            answers: Arc::default(),
        }
    }

    fn db(&self) -> records::Db {
        self.server.records_db()
    }

    /// A read-only file share library holding `files` (path, bytes), listed once.
    async fn share_library(&self, files: &[(&str, &[u8])]) -> (NodeId, FakeShare) {
        let library = self.new_library().await;
        let fake = FakeShare::new(ROOT);
        for (path, bytes) in files {
            fake.put_at(path, bytes, 1_700_000_000_000_000_000);
        }
        self.state.shares().set_fs(Arc::new(fake.clone()));
        let db = self.db();
        db.set_setting(self.admin.id, SHARE_ROOTS, json!([ROOT]))
            .await
            .unwrap();
        db.connect_source(&NewSource {
            library,
            kind: SourceKind::Share,
            owner: String::new(),
            repo: String::new(),
            branch: String::new(),
            folder: String::new(),
            location: Some(ROOT.to_owned()),
            mode: SourceMode::ReadOnly,
            token: None,
            poll_seconds: 60,
            connected_by: self.admin.id,
        })
        .await
        .unwrap();
        self.sync(library).await;
        (library, fake)
    }

    /// A read-and-write S3 library holding `objects`, listed once.
    async fn s3_library(&self, objects: &[(&str, &[u8])]) -> (NodeId, FakeS3) {
        let fake = FakeS3::start().await;
        fake.bucket(BUCKET);
        fake.require_keys(KEY_ID, SECRET);
        for (key, bytes) in objects {
            fake.put(BUCKET, key, bytes);
        }
        self.state
            .s3()
            .set_retry_wait_for_tests(Duration::from_millis(5));
        sqlx::query(
            "insert into settings (key, value, changed_at) values ($1, $2, now()) \
             on conflict (key) do update set value = excluded.value",
        )
        .bind(S3_ENDPOINTS)
        .bind(json!([{
            "name": ENDPOINT,
            "url": fake.origin(),
            "region": "us-east-1",
            "path_style": true,
            "allow": ["127.0.0.0/8"],
        }]))
        .execute(self.db().test_pool())
        .await
        .unwrap();
        let response = self
            .server
            .http(Some(&self.admin))
            .post(
                self.server
                    .url(&format!("/api/sites/{}/libraries/s3", self.site.0)),
            )
            .json(&json!({
                "name": "Bucket",
                "endpoint": ENDPOINT,
                "bucket": BUCKET,
                "prefix": "",
                "access_key_id": KEY_ID,
                "secret_access_key": SECRET,
                "mode": "read_write",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body: Value = response.json().await.unwrap();
        let library = NodeId(body["id"].as_str().unwrap().parse().unwrap());
        self.sync(library).await;
        (library, fake)
    }

    /// A new, empty library in the site, for a source to be connected to.
    async fn new_library(&self) -> NodeId {
        let response = self
            .server
            .http(Some(&self.admin))
            .post(
                self.server
                    .url(&format!("/api/nodes/{}/children", self.site.0)),
            )
            .json(&json!({ "kind": "library", "name": format!("L{}", Uuid::new_v4().simple()) }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body: Value = response.json().await.unwrap();
        NodeId(body["id"].as_str().unwrap().parse().unwrap())
    }

    async fn sync(&self, library: NodeId) {
        let _ = sync_once(&self.state, library, OffsetDateTime::UNIX_EPOCH)
            .await
            .unwrap();
    }

    /// A call as DriveCraft makes it; the body is kept for the search for secrets.
    async fn call(
        &self,
        method: Method,
        path: &str,
    ) -> (StatusCode, reqwest::header::HeaderMap, String) {
        let response = reqwest::Client::builder()
            .timeout(common::TIMEOUT)
            .build()
            .unwrap()
            .request(method, self.server.url(path))
            .bearer_auth(&self.key)
            .send()
            .await
            .unwrap();
        self.finished(response).await
    }

    async fn finished(
        &self,
        response: reqwest::Response,
    ) -> (StatusCode, reqwest::header::HeaderMap, String) {
        let status = response.status();
        let headers = response.headers().clone();
        let text = String::from_utf8_lossy(&response.bytes().await.unwrap()).into_owned();
        self.answers
            .lock()
            .unwrap()
            .push(format!("{headers:?} {text}"));
        (status, headers, text)
    }

    async fn json(&self, path: &str) -> (StatusCode, Value) {
        let (status, _, text) = self.call(Method::GET, path).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// The whole listing of `library`: its items, and the bookmark.
    async fn listing(&self, library: NodeId) -> (Vec<Value>, String) {
        let mut items = Vec::new();
        let mut path = format!("/api/sync/v1/libraries/{}/changes", library.0);
        loop {
            let (status, page) = self.json(&path).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            items.extend(page["items"].as_array().unwrap().iter().cloned());
            match page["next"].as_str() {
                Some(next) => {
                    path = format!("/api/sync/v1/libraries/{}/changes?page={next}", library.0);
                }
                None => return (items, page["bookmark"].as_str().unwrap().to_owned()),
            }
        }
    }

    /// The changes of `library` after `bookmark`, read again from each new bookmark until the
    /// item `wanted` (a name) is among them, as a client does: another transaction still open
    /// holds the horizon back, so a change may arrive on a later read. The newest state of
    /// each item named, and the bookmark to go on from.
    async fn changes(&self, library: NodeId, bookmark: &str, wanted: &str) -> (Vec<Value>, String) {
        let mut bookmark = bookmark.to_owned();
        let mut found: Vec<Value> = Vec::new();
        for _ in 0..100 {
            let (status, page) = self
                .json(&format!(
                    "/api/sync/v1/libraries/{}/changes?after={bookmark}",
                    library.0
                ))
                .await;
            assert_eq!(status, StatusCode::OK, "{page}");
            for item in page["items"].as_array().unwrap() {
                found.retain(|old| old["id"] != item["id"]);
                found.push(item.clone());
            }
            bookmark = page["bookmark"].as_str().unwrap().to_owned();
            if found.iter().any(|item| item["name"] == wanted) {
                return (found, bookmark);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{wanted} never came in the changes: {found:?}");
    }
    async fn item(&self, library: NodeId, id: &str) -> Value {
        let (status, item) = self
            .json(&format!("/api/sync/v1/libraries/{}/items/{id}", library.0))
            .await;
        assert_eq!(status, StatusCode::OK, "{item}");
        item
    }

    async fn download(
        &self,
        library: NodeId,
        id: &str,
    ) -> (StatusCode, reqwest::header::HeaderMap, String) {
        self.call(
            Method::GET,
            &format!("/api/sync/v1/libraries/{}/items/{id}/content", library.0),
        )
        .await
    }

    /// Uploads `content` as a new file `name` at the top of `library`, as the PC does; the
    /// answer of the finish.
    async fn upload_new(&self, library: NodeId, name: &str, content: &[u8]) -> (StatusCode, Value) {
        let client = reqwest::Client::new();
        let started = client
            .post(self.server.url("/api/uploads"))
            .bearer_auth(&self.key)
            .json(&json!({
                "parent": library.0.to_string(),
                "name": name,
                "size": content.len(),
                "sha256": sha_hex(content),
            }))
            .send()
            .await
            .unwrap();
        let (status, _, text) = self.finished(started).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let id = serde_json::from_str::<Value>(&text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let sent = client
            .put(self.server.url(&format!("/api/uploads/{id}")))
            .bearer_auth(&self.key)
            .header(
                CONTENT_RANGE,
                format!("bytes 0-{}/{}", content.len() - 1, content.len()),
            )
            .body(content.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(sent.status(), StatusCode::OK);
        let finished = client
            .post(self.server.url(&format!("/api/uploads/{id}/finish")))
            .bearer_auth(&self.key)
            .send()
            .await
            .unwrap();
        let (status, _, text) = self.finished(finished).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// The id of the file `name` of `library` as the listing names it.
    async fn id_of(&self, library: NodeId, name: &str) -> String {
        let (items, _) = self.listing(library).await;
        items
            .iter()
            .find(|item| item["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed"))["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

#[tokio::test]
async fn s3_item_syncs_both_ways_without_keys_in_answers() {
    let env = Env::new().await;
    let (library, fake) = env.s3_library(&[("a.txt", b"hello")]).await;

    // The library says what it is.
    let (status, page) = env.json("/api/sync/v1/libraries").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let entry = page["libraries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == library.0.to_string())
        .expect("the bucket library is listed")
        .clone();
    assert_eq!(entry["kind"], "s3");
    assert_eq!(entry["on_demand"], true);
    assert_eq!(entry["read_only"], false);
    assert_eq!(entry["files"], 1);
    assert_eq!(entry["size"], 5);

    // Down: the object is an item with its size and a version, and its bytes come on request
    // under that version.
    let (items, bookmark) = env.listing(library).await;
    let item = items.iter().find(|item| item["name"] == "a.txt").unwrap();
    let id = item["id"].as_str().unwrap().to_owned();
    assert_eq!(item["size"], 5);
    assert!(!item["version"].as_str().unwrap().is_empty(), "{item}");
    let (status, headers, body) = env.download(library, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "hello");
    assert_eq!(headers["x-version"], item["version"].as_str().unwrap());
    assert_eq!(headers["x-sha256"], sha_hex(b"hello").as_str());

    // Up: a new file is answered once it is queued, and reaches the bucket when the queue runs.
    let (status, answer) = env.upload_new(library, "b.txt", b"from the PC").await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["saving"], true, "{answer}");
    assert!(fake.object(BUCKET, "b.txt").is_none(), "not written yet");
    assert_eq!(write_due(&env.state, OffsetDateTime::now_utc()).await, 1);
    assert_eq!(fake.object(BUCKET, "b.txt").unwrap().bytes, b"from the PC");

    // And it comes back in the change list as an item of its own, whose download carries the
    // version the item names.
    let (changed, _) = env.changes(library, &bookmark, "b.txt").await;
    let b = changed
        .iter()
        .find(|item| item["name"] == "b.txt")
        .unwrap_or_else(|| panic!("b.txt is not in {changed:?}"));
    assert_eq!(b["size"], 11);
    let (status, headers, body) = env.download(library, b["id"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "from the PC");
    assert_eq!(headers["x-version"], b["version"].as_str().unwrap());

    // No answer gave away a credential of the source.
    for answer in env.answers.lock().unwrap().iter() {
        assert!(!answer.contains(KEY_ID), "key id in {answer}");
        assert!(!answer.contains(SECRET), "secret in {answer}");
    }
}

#[tokio::test]
async fn share_library_is_on_demand_with_size() {
    let env = Env::new().await;
    let (library, _fake) = env
        .share_library(&[("a.txt", b"hello"), ("dir/b.bin", b"0123456789")])
        .await;
    let (status, page) = env.json("/api/sync/v1/libraries").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let entry = page["libraries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == library.0.to_string())
        .expect("the share library is listed")
        .clone();
    assert_eq!(entry["kind"], "share");
    assert_eq!(entry["on_demand"], true);
    assert_eq!(entry["read_only"], true);
    assert_eq!(entry["size"], 15);
    assert_eq!(entry["files"], 2);
    // The share's own location is not part of the answer.
    assert!(!page.to_string().contains("approved"), "{page}");
}

#[tokio::test]
async fn unavailable_source_marks_items_and_download_503() {
    let env = Env::new().await;
    let (library, fake) = env
        .share_library(&[("a.txt", b"hello"), ("b.txt", b"world")])
        .await;
    let (items, bookmark) = env.listing(library).await;
    let a = items.iter().find(|item| item["name"] == "a.txt").unwrap();
    assert!(a["unavailable"].is_null(), "{a}");
    let a_id = a["id"].as_str().unwrap().to_owned();

    // The source refuses the file: the change list says so, with the library page's reason.
    sqlx::query("update source_items set unavailable = 'denied' where node_id = $1")
        .bind(a_id.parse::<Uuid>().unwrap())
        .execute(env.db().test_pool())
        .await
        .unwrap();
    let (changed, _) = env.changes(library, &bookmark, "a.txt").await;
    let changed_a = changed
        .iter()
        .find(|item| item["id"] == a_id.as_str())
        .unwrap();
    assert_eq!(changed_a["unavailable"], "denied", "{changed_a}");
    assert_eq!(env.item(library, &a_id).await["unavailable"], "denied");
    let (status, _, body) = env.download(library, &a_id).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["error"], "unavailable");
    assert_eq!(answer["reason"], "denied");

    // A share that cannot be reached: the file never read answers offline.
    let b_id = env.id_of(library, "b.txt").await;
    fake.offline(true);
    let (status, _, body) = env.download(library, &b_id).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["error"], "unavailable");
    assert_eq!(answer["reason"], "offline");
}

#[tokio::test]
async fn source_item_reinserted_is_a_change() {
    let env = Env::new().await;
    let (library, _fake) = env
        .share_library(&[("a.txt", b"hello"), ("b.txt", b"world")])
        .await;
    let (items, bookmark) = env.listing(library).await;
    let a = items.iter().find(|item| item["name"] == "a.txt").unwrap();
    let a_id = a["id"].as_str().unwrap().parse::<Uuid>().unwrap();

    // A source path that changes deletes the item's row and inserts another: no update.
    let mut tx = env.db().test_pool().begin().await.unwrap();
    for sql in [
        "create temp table moved on commit drop as select * from source_items where node_id = $1",
        "delete from source_items where node_id = $1",
        "insert into source_items select * from moved where node_id = $1",
    ] {
        sqlx::query(sql).bind(a_id).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    let (changed, _) = env.changes(library, &bookmark, "a.txt").await;
    assert!(changed.iter().any(|item| item["name"] == "a.txt"));
}
#[tokio::test]
async fn sha_absent_then_filled_after_download() {
    let env = Env::new().await;
    let (library, _fake) = env.share_library(&[("a.txt", b"hello")]).await;
    let (items, bookmark) = env.listing(library).await;
    let a = items.iter().find(|item| item["name"] == "a.txt").unwrap();
    let id = a["id"].as_str().unwrap().to_owned();
    let version = a["version"].as_str().unwrap().to_owned();
    assert!(a["sha256"].is_null(), "no checksum before a read: {a}");
    assert!(!version.is_empty());

    // The first download computes it, under the version the item named.
    let (status, headers, body) = env.download(library, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers["x-version"], version.as_str());
    assert_eq!(headers["x-sha256"], sha_hex(b"hello").as_str());

    // The next read of the item carries it, and so does the change list.
    let item = env.item(library, &id).await;
    assert_eq!(item["sha256"], sha_hex(b"hello"));
    assert_eq!(item["version"], version.as_str());
    let (changed, _) = env.changes(library, &bookmark, "a.txt").await;
    let changed_a = changed
        .iter()
        .find(|item| item["id"] == id.as_str())
        .unwrap();
    assert_eq!(changed_a["sha256"], sha_hex(b"hello"), "{changed_a}");
}
