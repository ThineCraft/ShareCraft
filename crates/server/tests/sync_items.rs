//! Reading single items and downloading file contents through the sync interface (design 5.3,
//! 5.4): `items/{id}`, `items/{id}/children`, `items/{id}/child?name=` and `items/{id}/content`,
//! each as the person behind the device key sees the library.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::DocId;
use common::{FileClient, TestServer, TestUser, spawn_server};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const REDIRECT: &str = "http://127.0.0.1:50321/";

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

    /// `GET /api/sync/v1/libraries/{library}/items/{tail}` with `key`.
    async fn get(&self, key: &str, tail: &str) -> reqwest::Response {
        self.get_in(key, &self.library, tail).await
    }

    async fn get_in(&self, key: &str, library: &str, tail: &str) -> reqwest::Response {
        reqwest::Client::builder()
            .timeout(common::TIMEOUT)
            .build()
            .unwrap()
            .get(
                self.server
                    .url(&format!("/api/sync/v1/libraries/{library}/items/{tail}")),
            )
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
    }

    /// The status and text of one read.
    async fn read(&self, key: &str, tail: &str) -> (StatusCode, String) {
        let answer = self.get(key, tail).await;
        (answer.status(), answer.text().await.unwrap())
    }
}

/// Saves `bytes` as the content of `file`, and waits until the item names the new revision.
async fn save(w: &World, key: &str, file: &str, bytes: &'static str) -> Value {
    let doc = DocId(file.parse().unwrap());
    let seat = FileClient::connect_as(&w.server, doc, &w.root).await;
    let saved = w
        .server
        .http(Some(&w.root))
        .put(w.server.url(&format!("/api/docs/{file}/content")))
        .header("x-sharecraft-seat", seat.token().unwrap())
        .body(bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    for _ in 0..50 {
        let (status, text) = w.read(key, file).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let item: Value = serde_json::from_str(&text).unwrap();
        if item["size"] == bytes.len() {
            return item;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the saved revision never showed in the item");
}

/// The `not_found` answer of a read that names nothing.
fn is_not_found(read: &(StatusCode, String)) -> bool {
    read.0 == StatusCode::NOT_FOUND
}

#[tokio::test]
async fn item_children_child_answer_as_the_caller_sees() {
    let w = world().await;
    let vic = w.server.user("Vic").await;
    w.grant(&w.site, &vic, "viewer").await;
    // P1 and P2 are closed to Vic; only the file deep inside is shared to him.
    let p1 = w.folder(&w.library, "P1").await;
    let p2 = w.folder(&p1, "P2").await;
    let shared = w.file(&p2, "shared.xlsx").await;
    let secret1 = w.file(&p1, "secret1.xlsx").await;
    let secret2 = w.file(&p2, "secret2.xlsx").await;
    let open = w.folder(&w.library, "Open").await;
    let plans = w.file(&open, "plans.xlsx").await;
    w.unshare(&p1, &vic).await;
    w.grant(&shared, &vic, "viewer").await;
    let key = w.key_for(&vic).await;

    // A folder reached only through what is below it is an ordinary folder item.
    let (status, text) = w.read(&key, &p1).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let folder: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(folder["id"], p1.as_str());
    assert_eq!(folder["name"], "P1");
    assert_eq!(folder["kind"], "folder");
    assert_eq!(folder["parent"], w.library.as_str());
    assert_eq!(folder["removed"], false);

    // Its children are only what leads to something Vic may open.
    let (status, text) = w.read(&key, &format!("{p1}/children")).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let page: Value = serde_json::from_str(&text).unwrap();
    let ids: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![p2.as_str()], "{text}");
    assert!(page["next"].is_null(), "{text}");
    for name in ["secret1", "secret2"] {
        assert!(!text.contains(name), "{name} in {text}");
    }

    // One level further down, the shared file; and by name.
    let (_, text) = w.read(&key, &format!("{p2}/children")).await;
    let page: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 1, "{text}");
    assert_eq!(page["items"][0]["id"], shared.as_str());
    assert_eq!(page["items"][0]["name"], "shared.xlsx");
    let (status, text) = w.read(&key, &format!("{p1}/child?name=P2")).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let child: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(child["id"], p2.as_str());
    assert_eq!(child["parent"], p1.as_str());

    // What is closed to him is a plain not found, by id and by name.
    assert!(is_not_found(&w.read(&key, &secret1).await));
    assert!(is_not_found(&w.read(&key, &secret2).await));
    assert!(is_not_found(
        &w.read(&key, &format!("{p1}/child?name=secret1.xlsx")).await
    ));
    assert!(is_not_found(
        &w.read(&key, &format!("{p2}/child?name=secret2.xlsx")).await
    ));

    // The open folder reads in full.
    let (_, text) = w.read(&key, &format!("{open}/children")).await;
    let page: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(page["items"][0]["id"], plans.as_str(), "{text}");

    // And a file is no folder.
    assert!(is_not_found(
        &w.read(&key, &format!("{shared}/children")).await
    ));
}

#[tokio::test]
async fn child_name_ignores_case() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let folder = w.folder(&w.library, "Reports").await;
    let file = w.file(&folder, "Budget.XLSX").await;

    for name in ["budget.xlsx", "BUDGET.xlsx", "Budget.XLSX"] {
        let (status, text) = w.read(&key, &format!("{folder}/child?name={name}")).await;
        assert_eq!(status, StatusCode::OK, "{name}: {text}");
        let item: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(item["id"], file.as_str(), "{name}");
        assert_eq!(item["name"], "Budget.XLSX");
        assert_eq!(item["parent"], folder.as_str());
    }
    // At the top of the library, too, and a name nobody has.
    let (status, _) = w
        .read(&key, &format!("{}/child?name=REPORTS", w.library))
        .await;
    assert_eq!(status, StatusCode::OK);
    let missing = w
        .read(&key, &format!("{folder}/child?name=nothing.xlsx"))
        .await;
    assert!(is_not_found(&missing));
}

#[tokio::test]
async fn download_resumes_with_range_and_carries_version_and_sha() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let file = w.file(&w.library, "notes.xlsx").await;
    let bytes = "0123456789abcdefghij";
    let item = save(&w, &key, &file, bytes).await;
    let version = item["version"].as_str().unwrap().to_owned();
    assert!(!version.is_empty());
    let sha = revisions::hex(&Sha256::digest(bytes.as_bytes()));

    let whole = w.get(&key, &format!("{file}/content")).await;
    assert_eq!(whole.status(), StatusCode::OK);
    assert_eq!(whole.headers()["x-version"], version.as_str());
    assert_eq!(whole.headers()["x-sha256"], sha.as_str());
    assert_eq!(whole.headers()["accept-ranges"], "bytes");
    assert_eq!(whole.text().await.unwrap(), bytes);

    // A resumed download: the rest from byte 10, still naming the same version and checksum.
    let client = reqwest::Client::new();
    let rest = client
        .get(w.server.url(&format!(
            "/api/sync/v1/libraries/{}/items/{file}/content",
            w.library
        )))
        .bearer_auth(&key)
        .header("range", "bytes=10-")
        .send()
        .await
        .unwrap();
    assert_eq!(rest.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(rest.headers()["content-range"], "bytes 10-19/20");
    assert_eq!(rest.headers()["x-version"], version.as_str());
    assert_eq!(rest.headers()["x-sha256"], sha.as_str());
    assert_eq!(rest.text().await.unwrap(), &bytes[10..]);

    // A cookie is no key.
    let browser = w
        .server
        .http(Some(&w.root))
        .get(w.server.url(&format!(
            "/api/sync/v1/libraries/{}/items/{file}/content",
            w.library
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(browser.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn native_file_item_carries_sha256() {
    let w = world().await;
    let key = w.key_for(&w.root).await;
    let file = w.file(&w.library, "notes.xlsx").await;
    let bytes = "checksummed bytes";
    let item = save(&w, &key, &file, bytes).await;
    let sha = revisions::hex(&Sha256::digest(bytes.as_bytes()));

    // The item read, the download's header, the folder listing and the change list agree.
    assert_eq!(item["sha256"], sha.as_str(), "{item}");
    let download = w.get(&key, &format!("{file}/content")).await;
    assert_eq!(download.headers()["x-sha256"], sha.as_str());

    let (_, text) = w.read(&key, &format!("{}/children", w.library)).await;
    let page: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(page["items"][0]["sha256"], sha.as_str(), "{text}");

    let client = reqwest::Client::new();
    let changes = |query: String| {
        let client = client.clone();
        let url = w.server.url(&format!(
            "/api/sync/v1/libraries/{}/changes{query}",
            w.library
        ));
        let key = key.clone();
        async move {
            let answer = client.get(url).bearer_auth(key).send().await.unwrap();
            assert_eq!(answer.status(), StatusCode::OK);
            answer.json::<Value>().await.unwrap()
        }
    };
    let listing = changes(String::new()).await;
    let listed = listing["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == file.as_str())
        .unwrap_or_else(|| panic!("the file is not in {listing}"));
    assert_eq!(listed["sha256"], sha.as_str(), "{listing}");

    // A change read: a bookmark from before a second file is saved, then that file's change.
    let bookmark = listing["bookmark"].as_str().unwrap().to_owned();
    let other = w.file(&w.library, "other.xlsx").await;
    let bytes2 = "second bytes, longer";
    save(&w, &key, &other, bytes2).await;
    let sha2 = revisions::hex(&Sha256::digest(bytes2.as_bytes()));
    let mut seen = Value::Null;
    for _ in 0..50 {
        let read = changes(format!("?after={bookmark}")).await;
        let found = read["items"]
            .as_array()
            .unwrap()
            .iter()
            .rfind(|item| item["id"] == other.as_str() && item["size"] == bytes2.len());
        if let Some(found) = found {
            seen = found.clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(seen["sha256"], sha2.as_str(), "{seen}");
}

#[tokio::test]
async fn items_not_open_are_not_found() {
    let w = world().await;
    let vic = w.server.user("Vic").await;
    w.grant(&w.site, &vic, "viewer").await;
    let secret = w.folder(&w.library, "Board-only").await;
    let salary = w.file(&secret, "salary.xlsx").await;
    let gone = w.file(&w.library, "gone.xlsx").await;
    let other = {
        let (status, body) = w
            .call(
                Method::POST,
                &format!("/api/sites/{}/libraries", w.site),
                Some(json!({ "name": "Second", "kind": "document" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_owned()
    };
    let elsewhere = w.file(&other, "elsewhere.xlsx").await;
    w.unshare(&secret, &vic).await;
    let (status, _) = w
        .call(Method::DELETE, &format!("/api/nodes/{gone}"), None)
        .await;
    assert!(status.is_success());
    let key = w.key_for(&vic).await;

    // Hidden, deleted, in another library and never made all answer alike.
    let nothing = Uuid::new_v4().to_string();
    let expected = w.read(&key, &nothing).await;
    assert!(is_not_found(&expected));
    for id in [&secret, &salary, &gone, &elsewhere] {
        for tail in [
            id.to_string(),
            format!("{id}/children"),
            format!("{id}/child?name=x"),
            format!("{id}/content"),
        ] {
            let got = w.read(&key, &tail).await;
            assert!(is_not_found(&got), "{tail}: {got:?}");
            assert_eq!(got.1, expected.1, "{tail}");
        }
    }
    // Not even the name of a hidden child through its parent that is open.
    let by_name = w
        .read(&key, &format!("{}/child?name=Board-only", w.library))
        .await;
    assert!(is_not_found(&by_name), "{by_name:?}");
    // A library that is not one, or one that is not theirs to name, is a not found too.
    let bogus = w.get_in(&key, &nothing, &salary).await;
    assert_eq!(bogus.status(), StatusCode::NOT_FOUND);
}
