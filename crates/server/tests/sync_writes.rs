//! Writes through the sync interface (design 5.4, D255 to D257): uploads with a device key and
//! a modified time, new folders, moves and renames, deletes to the recycle bin, and the
//! permissions read. Each is judged as the browser's route is, and answers its error names.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::DocId;
use common::{FileClient, TestServer, TestUser, spawn_server};
use records::{NewSource, SourceKind, SourceMode};
use reqwest::header::{CONTENT_RANGE, COOKIE};
use reqwest::{Method, StatusCode};
use revisions::BlobRef;
use serde_json::{Value, json};
use uuid::Uuid;

const REDIRECT: &str = "http://127.0.0.1:50321/";
const DEVICE: &str = "Test PC";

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

fn parse(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(bytes).unwrap_or(Value::Null)
    }
}

/// `n` bytes that are not all alike.
fn bytes(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| u8::try_from((i * 31 + usize::from(seed) * 7) % 251).unwrap())
        .collect()
}

impl World {
    /// A browser call as Root, with `Origin` and cookie.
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
        (status, parse(&response.bytes().await.unwrap()))
    }

    /// The key of `user`'s PC, signed in as DriveCraft does.
    async fn key_for(&self, user: &TestUser) -> String {
        let verifier = format!("verifier-{}", Uuid::new_v4().simple());
        let code = self
            .server
            .records_db()
            .add_device_code(
                user.id,
                DEVICE,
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

    /// A call as DriveCraft makes it: the key as a bearer, no cookie, no `Origin`.
    async fn sync(
        &self,
        key: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = reqwest::Client::builder()
            .timeout(common::TIMEOUT)
            .build()
            .unwrap()
            .request(method, self.server.url(path))
            .bearer_auth(key);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        (status, parse(&response.bytes().await.unwrap()))
    }

    /// A call under `/api/sync/v1/libraries/{library}/` (of the world's library).
    async fn lib(
        &self,
        key: &str,
        method: Method,
        tail: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let path = format!("/api/sync/v1/libraries/{}/{tail}", self.library);
        self.sync(key, method, &path, body).await
    }

    /// The item `id` as the key's person sees it.
    async fn item(&self, key: &str, id: &str) -> (StatusCode, Value) {
        self.lib(key, Method::GET, &format!("items/{id}"), None)
            .await
    }

    /// Waits until the item `id` has `size` bytes (its revision is recorded), and returns it.
    async fn item_of_size(&self, key: &str, id: &str, size: usize) -> Value {
        for _ in 0..100 {
            let (status, item) = self.item(key, id).await;
            if status == StatusCode::OK && item["size"] == size {
                return item;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the item {id} never had {size} bytes");
    }

    /// Starts an upload as the key's PC, with `body` plus the size and checksum of `content`.
    async fn start(&self, key: &str, mut body: Value, content: &[u8]) -> reqwest::Response {
        body["size"] = json!(content.len());
        body["sha256"] = json!(BlobRef::of(content).hex());
        reqwest::Client::new()
            .post(self.server.url("/api/uploads"))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    /// Sends all of `content` to session `id` in one chunk.
    async fn send(&self, key: &str, id: &str, content: &[u8]) {
        let response = reqwest::Client::new()
            .put(self.server.url(&format!("/api/uploads/{id}")))
            .bearer_auth(key)
            .header(
                CONTENT_RANGE,
                format!("bytes 0-{}/{}", content.len() - 1, content.len()),
            )
            .body(content.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn finish(&self, key: &str, id: &str) -> (StatusCode, Value) {
        let response = reqwest::Client::new()
            .post(self.server.url(&format!("/api/uploads/{id}/finish")))
            .bearer_auth(key)
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, parse(&response.bytes().await.unwrap()))
    }

    /// Uploads `content` as a new file `name` in `parent`, as the key's PC; the answer of the
    /// finish.
    async fn upload_new(
        &self,
        key: &str,
        parent: &str,
        name: &str,
        content: &[u8],
        modified: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut body = json!({ "parent": parent, "name": name });
        if let Some(modified) = modified {
            body["modified"] = json!(modified);
        }
        let started = self.start(key, body, content).await;
        assert_eq!(started.status(), StatusCode::CREATED);
        let id = started.json::<Value>().await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        self.send(key, &id, content).await;
        self.finish(key, &id).await
    }

    /// Uploads `content` as a new version of `doc` made from `base`; the answer of the start
    /// when it is refused, else of the finish.
    async fn upload_version(
        &self,
        key: &str,
        doc: &str,
        base: &str,
        content: &[u8],
        modified: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut body = json!({ "doc": doc, "base": base });
        if let Some(modified) = modified {
            body["modified"] = json!(modified);
        }
        let started = self.start(key, body, content).await;
        if started.status() != StatusCode::CREATED {
            let status = started.status();
            return (status, parse(&started.bytes().await.unwrap()));
        }
        let id = started.json::<Value>().await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        self.send(key, &id, content).await;
        self.finish(key, &id).await
    }

    /// A new folder in `parent`, made by the browser as Root.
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
}

#[tokio::test]
async fn upload_with_device_key_and_modified_time() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let content = bytes(20_000, 1);

    // A new file, as DriveCraft sends it: a bearer key and no `Origin`.
    let (status, body) = w
        .upload_new(
            &key,
            &w.library,
            "Report.pdf",
            &content,
            Some("2020-01-02T03:04:05Z"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let item = w.item_of_size(&key, &id, content.len()).await;
    assert_eq!(item["modified"], "2020-01-02T03:04:05Z", "{item}");
    let first = item["version"].as_str().unwrap().to_owned();

    // A new version carries its own modified time; another without one is dated by its save.
    let more = bytes(21_000, 2);
    let (status, body) = w
        .upload_version(&key, &id, &first, &more, Some("2021-06-07T08:09:10Z"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = w.item_of_size(&key, &id, more.len()).await;
    assert_eq!(item["modified"], "2021-06-07T08:09:10Z", "{item}");
    let second = item["version"].as_str().unwrap().to_owned();
    assert_ne!(first, second);
    let last = bytes(22_000, 3);
    let (status, body) = w.upload_version(&key, &id, &second, &last, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = w.item_of_size(&key, &id, last.len()).await;
    assert_ne!(item["modified"], "2021-06-07T08:09:10Z", "{item}");
    assert!(
        item["modified"].as_str().unwrap().starts_with("2026")
            || item["modified"].as_str().unwrap() > "2022",
        "{item}"
    );

    // A time that is not RFC 3339 is refused.
    let refused = w
        .start(
            &key,
            json!({ "parent": w.library, "name": "x.pdf", "modified": "yesterday" }),
            &content,
        )
        .await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // The events carry the PC's name.
    let doc = DocId(id.parse().unwrap());
    let events = common::wait_events(&w.server.records_db(), doc, |events| {
        events
            .iter()
            .filter(|e| e.kind == "upload.completed")
            .count()
            >= 3
    })
    .await;
    for event in events.iter().filter(|e| e.kind == "upload.completed") {
        assert_eq!(event.detail["device"], DEVICE, "{event:?}");
    }
}

/// `now` moved by `by`, as RFC 3339 text.
fn from_now(by: time::Duration) -> String {
    (time::OffsetDateTime::now_utc() + by)
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

#[tokio::test]
async fn modified_time_lands_on_this_uploads_revision() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let db = w.server.records_db();
    let at = |text: &str| {
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).unwrap()
    };

    // A new file: its first revision has the time as soon as the upload finishes.
    let first = bytes(5_000, 1);
    let (status, body) = w
        .upload_new(
            &key,
            &w.library,
            "a.pdf",
            &first,
            Some("2020-01-02T03:04:05Z"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let doc = DocId(id.parse().unwrap());
    let one = db.document(doc).await.unwrap().unwrap().revision.unwrap();
    assert_eq!(
        db.revision_modified(doc, &one).await.unwrap(),
        Some(at("2020-01-02T03:04:05Z"))
    );

    // A new version: the time belongs to the revision the finish answers, with no wait for the
    // recorder, and the first revision keeps its own.
    let more = bytes(6_000, 2);
    let (status, body) = w
        .upload_version(&key, &id, &one, &more, Some("2021-06-07T08:09:10Z"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let two = body["revision"].as_str().unwrap().to_owned();
    assert_ne!(one, two);
    assert_eq!(
        db.revision_modified(doc, &two).await.unwrap(),
        Some(at("2021-06-07T08:09:10Z"))
    );
    assert_eq!(
        db.revision_modified(doc, &one).await.unwrap(),
        Some(at("2020-01-02T03:04:05Z"))
    );

    // A later version sent without a time gets none of its own, and shows its save time.
    let last = bytes(7_000, 3);
    let (status, body) = w.upload_version(&key, &id, &two, &last, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let three = body["revision"].as_str().unwrap().to_owned();
    assert_eq!(db.revision_modified(doc, &three).await.unwrap(), None);
    let item = w.item_of_size(&key, &id, last.len()).await;
    assert_ne!(item["modified"], "2021-06-07T08:09:10Z", "{item}");
}

#[tokio::test]
async fn first_version_of_a_file_without_one_is_sent_with_no_base() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    // A file made empty in the browser has no revision: its `version` reads "".
    let (status, made) = w
        .call(
            Method::POST,
            "/api/docs",
            Some(json!({ "parent": w.library, "name": "empty.xlsx", "editor": "gridcraft" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap().to_owned();
    let (_, item) = w.item(&key, &id).await;
    assert_eq!(item["version"], "", "{item}");
    let content = bytes(300, 1);

    // `base: ""` is no revision id: refused, nothing started.
    let refused = w
        .start(&key, json!({ "doc": id, "base": "" }), &content)
        .await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"], "bad_request", "{body}");

    // Without `base` the upload is accepted and makes the file's first version.
    let started = w.start(&key, json!({ "doc": id }), &content).await;
    assert_eq!(started.status(), StatusCode::CREATED);
    let session = started.json::<Value>().await.unwrap();
    assert!(session["base"].is_null(), "{session}");
    let upload = session["id"].as_str().unwrap().to_owned();
    w.send(&key, &upload, &content).await;
    let (status, body) = w.finish(&key, &upload).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = w.item_of_size(&key, &id, content.len()).await;
    assert_eq!(item["version"], body["revision"], "{item}");
}

#[tokio::test]
async fn modified_time_in_the_far_future_is_refused() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let content = bytes(100, 1);

    // More than a day ahead: refused, for a new file and for a new version alike.
    for text in [
        from_now(time::Duration::days(2)),
        "9999-01-01T00:00:00Z".to_owned(),
    ] {
        let refused = w
            .start(
                &key,
                json!({ "parent": w.library, "name": "x.pdf", "modified": text }),
                &content,
            )
            .await;
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY, "{text}");
        let body: Value = refused.json().await.unwrap();
        assert_eq!(body["error"], "invalid_request", "{body}");
    }

    // Hours ahead (a PC whose clock is a little fast) and any past time are fine.
    for text in [
        from_now(time::Duration::hours(12)),
        from_now(-time::Duration::days(3650)),
        "1970-01-01T00:00:00Z".to_owned(),
    ] {
        let started = w
            .start(
                &key,
                json!({ "parent": w.library, "name": "y.pdf", "modified": text }),
                &content,
            )
            .await;
        assert_eq!(started.status(), StatusCode::CREATED, "{text}");
    }
}

#[tokio::test]
async fn device_key_and_cookie_do_not_mix_on_uploads() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let content = bytes(100, 1);
    let body = json!({
        "parent": w.library,
        "name": "a.pdf",
        "size": content.len(),
        "sha256": BlobRef::of(&content).hex(),
    });

    // A cookie alone, with no `Origin`, is refused as ever: a page cannot post for the person.
    let cookie_only = reqwest::Client::new()
        .post(w.server.url("/api/uploads"))
        .header(COOKIE, w.root.cookie.clone())
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(cookie_only.status(), StatusCode::FORBIDDEN);

    // The cookie does not make a bad key good, and a key does not need the cookie's `Origin`.
    let bad_key = reqwest::Client::new()
        .post(w.server.url("/api/uploads"))
        .header(COOKIE, w.root.cookie.clone())
        .bearer_auth("scd_not-a-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_key.status(), StatusCode::UNAUTHORIZED);
    let ok = w
        .start(
            &key,
            json!({ "parent": w.library, "name": "a.pdf" }),
            &content,
        )
        .await;
    assert_eq!(ok.status(), StatusCode::CREATED);

    // The browser's own uploads are as they were.
    let browser = w
        .server
        .http(Some(&w.root))
        .post(w.server.url("/api/uploads"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(browser.status(), StatusCode::CREATED);

    // Desktop sync off refuses a key's uploads, not the browser's.
    let switched = w
        .server
        .http(Some(&w.root))
        .put(w.server.url("/api/settings/sharing"))
        .json(&json!({ "desktop_sync": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(switched.status(), StatusCode::OK);
    let off = w
        .start(
            &key,
            json!({ "parent": w.library, "name": "b.pdf" }),
            &content,
        )
        .await;
    assert_eq!(off.status(), StatusCode::FORBIDDEN);
    assert_eq!(off.json::<Value>().await.unwrap()["error"], "sync_off");
    let browser = w
        .server
        .http(Some(&w.root))
        .post(w.server.url("/api/uploads"))
        .json(&json!({
            "parent": w.library,
            "name": "c.pdf",
            "size": content.len(),
            "sha256": BlobRef::of(&content).hex(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(browser.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn stale_base_is_name_or_version_conflict() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let one = bytes(5_000, 1);
    let (status, body) = w.upload_new(&key, &w.library, "Plan.pdf", &one, None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let first = w.item_of_size(&key, &id, one.len()).await["version"]
        .as_str()
        .unwrap()
        .to_owned();

    // A second save moves the file on.
    let two = bytes(6_000, 2);
    let (status, body) = w.upload_version(&key, &id, &first, &two, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = body["revision"].as_str().unwrap().to_owned();

    // A version made from the first is refused at the start, naming the current one.
    let stale = bytes(7_000, 3);
    let (status, body) = w.upload_version(&key, &id, &first, &stale, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["current"], second);

    // One started from the current version, overtaken before it finishes, is refused then.
    let slow = bytes(8_000, 4);
    let started = w
        .start(&key, json!({ "doc": id, "base": second }), &slow)
        .await;
    assert_eq!(started.status(), StatusCode::CREATED);
    let slow_id = started.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    w.send(&key, &slow_id, &slow).await;
    let overtaking = bytes(9_000, 5);
    let (status, body) = w
        .upload_version(&key, &id, &second, &overtaking, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let third = body["revision"].as_str().unwrap().to_owned();
    let (status, body) = w.finish(&key, &slow_id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["current"], third);

    // A new file of a name taken is DriveCraft's `Conflict` too: `name_taken`.
    let (status, body) = w
        .upload_new(&key, &w.library, "plan.PDF", &bytes(100, 9), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "name_taken");
}

#[tokio::test]
async fn being_edited_refused_while_seat_held() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let one = bytes(5_000, 1);
    let (_, body) = w.upload_new(&key, &w.library, "Seat.pdf", &one, None).await;
    let id = body["id"].as_str().unwrap().to_owned();
    let base = w.item_of_size(&key, &id, one.len()).await["version"]
        .as_str()
        .unwrap()
        .to_owned();

    // Someone opens it in an editor and holds the seat.
    let doc = DocId(id.parse().unwrap());
    let seat = FileClient::connect_as(&w.server, doc, &w.root).await;
    assert!(seat.token().is_some());
    let item = w.item(&key, &id).await.1;
    assert_eq!(item["live"], true, "{item}");

    let more = bytes(6_000, 2);
    let (status, body) = w.upload_version(&key, &id, &base, &more, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "being_edited");

    // Nothing was stored and the file is as it was.
    assert!(!w.server.blobs().contains(&BlobRef::of(&more).sha256));
    let item = w.item(&key, &id).await.1;
    assert_eq!(item["version"], base);
    assert_eq!(item["size"], one.len());
}

#[tokio::test]
async fn two_new_files_same_name_one_wins() {
    let w = world().await;
    let key_one = w.key_for(&w.root).await;
    let key_two = w.key_for(&w.root).await;
    let (a, b) = (bytes(30_000, 1), bytes(31_000, 2));

    // Two PCs each have their session fully sent, then finish together.
    let mut sessions = Vec::new();
    for (key, content) in [(&key_one, &a), (&key_two, &b)] {
        let started = w
            .start(
                key,
                json!({ "parent": w.library, "name": "Same.pdf" }),
                content,
            )
            .await;
        assert_eq!(started.status(), StatusCode::CREATED);
        let id = started.json::<Value>().await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        w.send(key, &id, content).await;
        sessions.push(id);
    }
    let (first, second) = tokio::join!(
        w.finish(&key_one, &sessions[0]),
        w.finish(&key_two, &sessions[1])
    );
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::CREATED, StatusCode::CONFLICT],
        "{first:?} {second:?}"
    );
    let lost = if first.0 == StatusCode::CONFLICT {
        &first.1
    } else {
        &second.1
    };
    assert_eq!(lost["error"], "name_taken", "{lost}");

    // One file of that name.
    let (_, page) = w
        .lib(
            &key_one,
            Method::GET,
            &format!("items/{}/children", w.library),
            None,
        )
        .await;
    let named = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["name"] == "Same.pdf")
        .count();
    assert_eq!(named, 1, "{page}");
}

#[tokio::test]
async fn folder_create_returns_existing() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let (status, made) = w
        .lib(
            &key,
            Method::POST,
            &format!("items/{}/folders", w.library),
            Some(json!({ "name": "Plans" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["kind"], "folder");
    assert_eq!(made["name"], "Plans");
    assert_eq!(made["parent"], w.library);

    // Again, even in other case: the one there, not an error.
    for name in ["Plans", "PLANS"] {
        let (status, again) = w
            .lib(
                &key,
                Method::POST,
                &format!("items/{}/folders", w.library),
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["id"], made["id"]);
    }
    // And inside it.
    let parent = made["id"].as_str().unwrap();
    let (status, inner) = w
        .lib(
            &key,
            Method::POST,
            &format!("items/{parent}/folders"),
            Some(json!({ "name": "2026" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{inner}");
    assert_eq!(inner["parent"], parent);

    // A file with the name is `name_taken`.
    let (status, file) = w
        .upload_new(&key, &w.library, "Budget.pdf", &bytes(50, 1), None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{file}");
    let (status, body) = w
        .lib(
            &key,
            Method::POST,
            &format!("items/{}/folders", w.library),
            Some(json!({ "name": "budget.pdf" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "name_taken");

    // A parent that is not there, or is a file, takes none.
    let (status, _) = w
        .lib(
            &key,
            Method::POST,
            &format!("items/{}/folders", Uuid::new_v4()),
            Some(json!({ "name": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let file = file["id"].as_str().unwrap();
    let (status, body) = w
        .lib(
            &key,
            Method::POST,
            &format!("items/{file}/folders"),
            Some(json!({ "name": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "wrong_place");

    // The event carries the PC.
    let created = w
        .server
        .records_db()
        .events_of_kind("node.created")
        .await
        .unwrap();
    assert!(
        created.iter().any(|e| e.detail["device"] == DEVICE),
        "{created:?}"
    );
}

#[tokio::test]
async fn read_only_folder_create_does_not_reveal_names() {
    let w = world().await;
    let vic = w.server.user("Vic").await;
    // Vic may only view the site; the folder `Board-only` is closed to Vic, `Shown` is open.
    let (status, body) = w
        .call(
            Method::PUT,
            &format!("/api/nodes/{}/access", w.site),
            Some(json!({ "email": vic.email, "role": "viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let hidden = w.folder(&w.library, "Board-only").await;
    w.folder(&w.library, "Shown").await;
    let (status, body) = w
        .call(
            Method::DELETE,
            &format!("/api/nodes/{hidden}/access/user/{}", vic.id.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let key = w.key_for(&vic).await;

    // A name a hidden folder has and one nothing has answer alike: forbidden, as Vic may add
    // nothing here.
    let mut answers = Vec::new();
    for name in ["Board-only", "board-only", "Nothing-by-this-name"] {
        let (status, body) = w
            .lib(
                &key,
                Method::POST,
                &format!("items/{}/folders", w.library),
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {body}");
        answers.push(body);
    }
    assert!(
        answers.windows(2).all(|pair| pair[0] == pair[1]),
        "{answers:?}"
    );
    // A folder that is open to Vic is still answered as the one there.
    let (status, body) = w
        .lib(
            &key,
            Method::POST,
            &format!("items/{}/folders", w.library),
            Some(json!({ "name": "Shown" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Shown");
}

#[tokio::test]
async fn move_rename_delete_check_version() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let dir = w.folder(&w.library, "Dir").await;
    let content = bytes(400, 1);
    let (_, file) = w
        .upload_new(&key, &w.library, "one.pdf", &content, None)
        .await;
    let id = file["id"].as_str().unwrap().to_owned();
    let version = w.item_of_size(&key, &id, content.len()).await["version"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = format!("items/{id}");

    // A stale version changes nothing.
    let (status, body) = w
        .lib(
            &key,
            Method::PATCH,
            &path,
            Some(json!({ "name": "two.pdf", "version": "0000" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "stale_version");
    assert_eq!(w.item(&key, &id).await.1["name"], "one.pdf");

    // Rename, then move, each with the version read.
    let (status, renamed) = w
        .lib(
            &key,
            Method::PATCH,
            &path,
            Some(json!({ "name": "two.pdf", "version": version })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["name"], "two.pdf");
    let (status, moved) = w
        .lib(
            &key,
            Method::PATCH,
            &path,
            Some(json!({ "parent": dir, "version": version })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["parent"], dir);
    assert_eq!(moved["name"], "two.pdf");

    // Both together, back to the library.
    let (status, both) = w
        .lib(
            &key,
            Method::PATCH,
            &path,
            Some(json!({ "parent": w.library, "name": "three.pdf", "version": version })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{both}");
    assert_eq!(
        (both["parent"].as_str(), both["name"].as_str()),
        (Some(w.library.as_str()), Some("three.pdf"))
    );

    // The same checks and errors as the browser's: a taken name, an unknown parent, a file as
    // the parent, nothing asked, an extension changed.
    let (_, other) = w
        .upload_new(&key, &w.library, "four.pdf", &bytes(40, 2), None)
        .await;
    let other_id = other["id"].as_str().unwrap().to_owned();
    let (status, body) = w
        .lib(
            &key,
            Method::PATCH,
            &path,
            Some(json!({ "name": "FOUR.pdf", "version": version })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "name_taken");
    let (status, _) = w
        .lib(
            &key,
            Method::PATCH,
            &path,
            Some(json!({ "parent": Uuid::new_v4().to_string(), "version": version })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = w
        .lib(
            &key,
            Method::PATCH,
            &path,
            Some(json!({ "parent": other_id, "version": version })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = w
        .lib(
            &key,
            Method::PATCH,
            &path,
            Some(json!({ "version": version })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = w
        .lib(
            &key,
            Method::PATCH,
            &path,
            Some(json!({ "name": "three.docx", "version": version })),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");

    // The library itself is not changed from here.
    let (status, _) = w
        .lib(
            &key,
            Method::PATCH,
            &format!("items/{}", w.library),
            Some(json!({ "name": "Renamed", "version": "1" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A folder's version moves with it: the one read before the rename is stale after it.
    let before = w.item(&key, &dir).await.1["version"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, body) = w
        .lib(
            &key,
            Method::PATCH,
            &format!("items/{dir}"),
            Some(json!({ "name": "Dir2", "version": before })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = w
        .lib(
            &key,
            Method::PATCH,
            &format!("items/{dir}"),
            Some(json!({ "name": "Dir3", "version": before })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "stale_version");

    // Deleting asks for the version too.
    let (status, body) = w.lib(&key, Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = w
        .lib(&key, Method::DELETE, &format!("{path}?version=0000"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "stale_version");
    assert_eq!(w.item(&key, &id).await.0, StatusCode::OK);

    // The events carry the PC.
    let doc = DocId(id.parse().unwrap());
    let events = common::wait_events(&w.server.records_db(), doc, |events| {
        events.iter().any(|e| e.kind == "node.renamed")
            && events.iter().any(|e| e.kind == "node.moved")
    })
    .await;
    for event in events
        .iter()
        .filter(|e| e.kind == "node.renamed" || e.kind == "node.moved")
    {
        assert_eq!(event.detail["device"], DEVICE, "{event:?}");
    }
}

#[tokio::test]
async fn delete_goes_to_bin() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let dir = w.folder(&w.library, "Doomed").await;
    let (_, file) = w
        .upload_new(&key, &dir, "inside.pdf", &bytes(300, 1), None)
        .await;
    let id = file["id"].as_str().unwrap().to_owned();
    let version = w.item_of_size(&key, &id, 300).await["version"]
        .as_str()
        .unwrap()
        .to_owned();
    // The change list's bookmark before the delete.
    let (_, listing) = w.lib(&key, Method::GET, "changes", None).await;
    let bookmark = listing["bookmark"].as_str().unwrap().to_owned();

    let (status, _) = w
        .lib(
            &key,
            Method::DELETE,
            &format!("items/{id}?version={version}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(w.item(&key, &id).await.0, StatusCode::NOT_FOUND);

    // It is in the recycle bin, and the change list says it is gone.
    let (status, bin) = w
        .call(Method::GET, &format!("/api/sites/{}/bin", w.site), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{bin}");
    assert!(bin.to_string().contains("inside.pdf"), "{bin}");
    let (_, changes) = w
        .lib(
            &key,
            Method::GET,
            &format!("changes?after={bookmark}"),
            None,
        )
        .await;
    assert!(
        changes["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == id && item["removed"] == true),
        "{changes}"
    );

    // A whole folder goes with what is inside it.
    let dir_version = w.item(&key, &dir).await.1["version"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, _) = w
        .lib(
            &key,
            Method::DELETE,
            &format!("items/{dir}?version={dir_version}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(w.item(&key, &dir).await.0, StatusCode::NOT_FOUND);

    // The delete is recorded with the PC's name.
    let events = common::wait_events(
        &w.server.records_db(),
        DocId(id.parse().unwrap()),
        |events| events.iter().any(|e| e.kind == "node.deleted"),
    )
    .await;
    let deleted = events.iter().find(|e| e.kind == "node.deleted").unwrap();
    assert_eq!(deleted.detail["device"], DEVICE, "{deleted:?}");
}

#[tokio::test]
async fn read_only_library_refuses_writes() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let (status, library) = w
        .call(
            Method::POST,
            &format!("/api/nodes/{}/children", w.site),
            Some(json!({ "kind": "library", "name": "Repo" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{library}");
    let library = library["id"].as_str().unwrap().to_owned();
    w.server
        .records_db()
        .connect_source(&NewSource {
            library: library
                .parse::<Uuid>()
                .map(collab_core::ids::NodeId)
                .unwrap(),
            kind: SourceKind::Github,
            owner: "octo".to_owned(),
            repo: "handbook".to_owned(),
            branch: "main".to_owned(),
            folder: String::new(),
            location: None,
            mode: SourceMode::ReadOnly,
            token: None,
            poll_seconds: 300,
            connected_by: w.root.id,
        })
        .await
        .unwrap();

    let (status, body) = w
        .sync(
            &key,
            Method::POST,
            &format!("/api/sync/v1/libraries/{library}/items/{library}/folders"),
            Some(json!({ "name": "New" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_read_only");

    // An item that is there (a connected library holds what its source does, so it is put in
    // the database directly) is neither renamed nor deleted.
    let kept = Uuid::new_v4().to_string();
    sqlx::query(
        "insert into nodes (id, kind, parent_id, site_id, name, created_by, created_at) \
         values ($1, 'folder', $2, $3, 'Kept', $4, now())",
    )
    .bind(kept.parse::<Uuid>().unwrap())
    .bind(library.parse::<Uuid>().unwrap())
    .bind(w.site.parse::<Uuid>().unwrap())
    .bind(w.root.id.0)
    .execute(w.server.records_db().test_pool())
    .await
    .unwrap();
    let item = w
        .sync(
            &key,
            Method::GET,
            &format!("/api/sync/v1/libraries/{library}/items/{kept}"),
            None,
        )
        .await
        .1;
    let version = item["version"].as_str().unwrap().to_owned();
    let (status, body) = w
        .sync(
            &key,
            Method::PATCH,
            &format!("/api/sync/v1/libraries/{library}/items/{kept}"),
            Some(json!({ "name": "Renamed", "version": version })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_read_only");
    let (status, body) = w
        .sync(
            &key,
            Method::DELETE,
            &format!("/api/sync/v1/libraries/{library}/items/{kept}?version={version}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_read_only");

    let content = bytes(100, 1);
    let started = w
        .start(
            &key,
            json!({ "parent": library, "name": "a.pdf" }),
            &content,
        )
        .await;
    assert_eq!(started.status(), StatusCode::CONFLICT);
    assert_eq!(
        started.json::<Value>().await.unwrap()["error"],
        "source_read_only"
    );
}

#[tokio::test]
async fn blocked_type_and_quota_as_in_browser() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let content = bytes(500, 1);

    // A blocked type: the same refusal for the key as for the browser.
    let (status, body) = w
        .call(
            Method::PUT,
            "/api/settings/files",
            Some(json!({ "blocked_file_types": [".exe"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let by_key = w
        .start(
            &key,
            json!({ "parent": w.library, "name": "setup.exe" }),
            &content,
        )
        .await;
    let key_status = by_key.status();
    let key_body: Value = by_key.json().await.unwrap();
    let (browser_status, browser_body) = w
        .call(
            Method::POST,
            "/api/uploads",
            Some(json!({
                "parent": w.library,
                "name": "setup.exe",
                "size": content.len(),
                "sha256": BlobRef::of(&content).hex(),
            })),
        )
        .await;
    assert_eq!(key_status, StatusCode::UNPROCESSABLE_ENTITY, "{key_body}");
    assert_eq!(key_body["error"], "blocked_file_type");
    assert_eq!((key_status, &key_body), (browser_status, &browser_body));

    // A site with no room: `507 quota_exceeded`, as in the browser.
    let (status, body) = w
        .call(
            Method::PUT,
            &format!("/api/sites/{}/quota", w.site),
            Some(json!({ "bytes": 100 })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let over = w
        .start(
            &key,
            json!({ "parent": w.library, "name": "big.pdf" }),
            &content,
        )
        .await;
    assert_eq!(over.status(), StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(
        over.json::<Value>().await.unwrap()["error"],
        "quota_exceeded"
    );
}

#[tokio::test]
async fn permissions_owner_sees_all_others_only_theirs() {
    let w = world().await;
    let ann = w.server.user("Ann").await;
    let root_key = w.key_for(&w.root).await;
    let ann_key = w.key_for(&ann).await;

    // Ann may edit the library; Root owns it (an administrator).
    let (status, body) = w
        .call(
            Method::PUT,
            &format!("/api/nodes/{}/access", w.library),
            Some(json!({ "email": ann.email, "role": "editor" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let folder = w.folder(&w.library, "Shared").await;
    let ids = json!({ "ids": [folder, w.library] });

    // The owner sees every assignment on the scope, Ann's among them.
    let (status, body) = w
        .lib(&root_key, Method::POST, "permissions", Some(ids.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    for result in results {
        let list = result["permissions"].as_array().unwrap();
        assert!(list.len() > 1, "{body}");
        let hers = list
            .iter()
            .find(|entry| entry["id"] == ann.id.0.to_string())
            .unwrap_or_else(|| panic!("Ann is not listed: {body}"));
        assert_eq!(hers["kind"], "user");
        assert_eq!(hers["email"], ann.email);
        assert_eq!(hers["roles"], json!(["editor"]));
    }

    // Ann sees only her own.
    let (status, body) = w
        .lib(&ann_key, Method::POST, "permissions", Some(ids))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for result in body["results"].as_array().unwrap() {
        let list = result["permissions"].as_array().unwrap();
        assert_eq!(list.len(), 1, "{body}");
        assert_eq!(list[0]["id"], ann.id.0.to_string());
        assert_eq!(list[0]["email"], ann.email);
        assert_eq!(list[0]["roles"], json!(["editor"]));
    }

    // An item Ann cannot open answers exactly as one that is not there.
    let (status, hidden_site) = w
        .call(
            Method::POST,
            "/api/sites",
            Some(json!({ "name": "Secret" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, page) = w
        .call(
            Method::GET,
            &format!(
                "/api/nodes/{}/children",
                hidden_site["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    let hidden = page["items"][0]["id"].as_str().unwrap().to_owned();
    let unknown = Uuid::new_v4().to_string();
    let (status, body) = w
        .lib(
            &ann_key,
            Method::POST,
            "permissions",
            Some(json!({ "ids": [hidden, unknown, "not-an-id"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["results"],
        json!([
            { "id": hidden, "error": "not_found" },
            { "id": unknown, "error": "not_found" },
            { "id": "not-an-id", "error": "not_found" },
        ])
    );

    // At most twenty at a time.
    let many: Vec<String> = (0..21).map(|_| Uuid::new_v4().to_string()).collect();
    let (status, _) = w
        .lib(
            &ann_key,
            Method::POST,
            "permissions",
            Some(json!({ "ids": many })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let twenty: Vec<String> = many.into_iter().take(20).collect();
    let (status, body) = w
        .lib(
            &ann_key,
            Method::POST,
            "permissions",
            Some(json!({ "ids": twenty })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
