//! The fake GitHub's write side, checked with plain HTTP. Against the fake only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::fake_github::{FakeGithub, FakeRule};
use common::start_fake_github;
use serde_json::{Value, json};

const TOKEN: &str = "test-token";

struct Api {
    http: reqwest::Client,
    base: String,
}

impl Api {
    fn new(fake: &FakeGithub) -> Api {
        Api {
            http: reqwest::Client::new(),
            base: format!("{}/repos/octo-org/docs", fake.origin()),
        }
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> (u16, Value, reqwest::header::HeaderMap) {
        let response = request
            .header("authorization", format!("Bearer {TOKEN}"))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.json().await.unwrap_or(Value::Null);
        (status, body, headers)
    }

    async fn get(&self, tail: &str) -> (u16, Value) {
        let (status, body, _) = self
            .send(self.http.get(format!("{}{tail}", self.base)))
            .await;
        (status, body)
    }

    async fn post(&self, tail: &str, body: Value) -> (u16, Value) {
        let (status, body, _) = self
            .send(self.http.post(format!("{}{tail}", self.base)).json(&body))
            .await;
        (status, body)
    }

    async fn tree(&self, base: Option<&str>, entries: Value) -> String {
        let mut body = json!({ "tree": entries });
        if let Some(base) = base {
            body["base_tree"] = base.into();
        }
        let (status, answer) = self.post("/git/trees", body).await;
        assert_eq!(status, 201, "{answer}");
        answer["sha"].as_str().unwrap().to_owned()
    }

    async fn commit(&self, tree: &str, parent: &str) -> String {
        let (status, answer) = self
            .post(
                "/git/commits",
                json!({
                    "message": "A change",
                    "tree": tree,
                    "parents": [parent],
                    "author": { "name": "Ada", "email": "0123abcd@users.sharecraft.invalid" },
                }),
            )
            .await;
        assert_eq!(status, 201, "{answer}");
        answer["sha"].as_str().unwrap().to_owned()
    }

    async fn move_to(&self, sha: &str) -> (u16, Value) {
        let (status, body, _) = self
            .send(
                self.http
                    .patch(format!("{}/git/refs/heads/main", self.base))
                    .json(&json!({ "sha": sha, "force": false })),
            )
            .await;
        (status, body)
    }

    /// The paths and blob ids of the files in `tree`.
    async fn files(&self, tree: &str) -> Vec<(String, String)> {
        let (status, body) = self.get(&format!("/git/trees/{tree}?recursive=1")).await;
        assert_eq!(status, 200);
        let mut files: Vec<(String, String)> = body["tree"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["type"] == "blob")
            .map(|row| {
                (
                    row["path"].as_str().unwrap().to_owned(),
                    row["sha"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        files.sort();
        files
    }
}

async fn fake_with_files() -> (FakeGithub, String) {
    let fake = start_fake_github("octo-org", "docs").await;
    let first = fake.commit(
        "main",
        &[
            ("readme.md", b"hello".to_vec()),
            ("notes/a.md", b"a".to_vec()),
            ("notes/deep/b.md", b"b".to_vec()),
        ],
    );
    (fake, first.tree)
}

#[tokio::test]
async fn a_tree_on_a_base_changes_only_what_it_lists() {
    let (fake, base) = fake_with_files().await;
    let api = Api::new(&fake);
    let before = api.files(&base).await;
    let (status, blob) = api
        .post("/git/blobs", json!({ "content": "aGkgdGhlcmU=", "encoding": "base64" }))
        .await;
    assert_eq!(status, 201);
    let blob = blob["sha"].as_str().unwrap().to_owned();
    let tree = api
        .tree(
            Some(&base),
            json!([
                { "path": "readme.md", "mode": "100644", "type": "blob", "sha": blob },
                { "path": "new/c.txt", "mode": "100644", "type": "blob", "content": "inline" },
            ]),
        )
        .await;
    let after = api.files(&tree).await;
    assert_eq!(after.len(), 4);
    let readme = after.iter().find(|(p, _)| p == "readme.md").unwrap();
    assert_eq!(readme.1, blob);
    for kept in ["notes/a.md", "notes/deep/b.md"] {
        assert_eq!(
            after.iter().find(|(p, _)| p == kept),
            before.iter().find(|(p, _)| p == kept)
        );
    }
    let head = fake.last_commit("main");
    let commit = api.commit(&tree, &head).await;
    assert_eq!(api.move_to(&commit).await.0, 200);
    assert_eq!(fake.file_at("main", "readme.md").unwrap(), b"hi there");
    assert_eq!(fake.file_at("main", "new/c.txt").unwrap(), b"inline");
    let commits = fake.commits_on("main");
    assert_eq!(commits[0].author_name, "Ada");
    assert_eq!(commits[0].parent.as_deref(), Some(head.as_str()));
}

#[tokio::test]
async fn a_null_sha_removes_a_path() {
    let (fake, base) = fake_with_files().await;
    let api = Api::new(&fake);
    let tree = api
        .tree(
            Some(&base),
            json!([{ "path": "notes/a.md", "mode": "100644", "type": "blob", "sha": null }]),
        )
        .await;
    let paths: Vec<String> = api.files(&tree).await.into_iter().map(|f| f.0).collect();
    assert_eq!(paths, ["notes/deep/b.md", "readme.md"]);
    // A folder removed by name goes with all it holds.
    let tree = api
        .tree(
            Some(&base),
            json!([{ "path": "notes", "mode": "040000", "type": "tree", "sha": null }]),
        )
        .await;
    let paths: Vec<String> = api.files(&tree).await.into_iter().map(|f| f.0).collect();
    assert_eq!(paths, ["readme.md"]);
}

#[tokio::test]
async fn a_folder_set_to_a_tree_id_moves_whole() {
    let (fake, base) = fake_with_files().await;
    let api = Api::new(&fake);
    let notes = fake.tree_at("main", "notes").unwrap();
    let tree = api
        .tree(
            Some(&base),
            json!([
                { "path": "notes", "mode": "040000", "type": "tree", "sha": null },
                { "path": "archive/notes", "mode": "040000", "type": "tree", "sha": notes },
            ]),
        )
        .await;
    let before = api.files(&base).await;
    let after = api.files(&tree).await;
    let paths: Vec<&str> = after.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(
        paths,
        ["archive/notes/a.md", "archive/notes/deep/b.md", "readme.md"]
    );
    let blob_of = |files: &[(String, String)], path: &str| {
        files.iter().find(|f| f.0 == path).unwrap().1.clone()
    };
    assert_eq!(
        blob_of(&after, "archive/notes/deep/b.md"),
        blob_of(&before, "notes/deep/b.md")
    );
    let head = fake.last_commit("main");
    let commit = api.commit(&tree, &head).await;
    assert_eq!(api.move_to(&commit).await.0, 200);
    assert_eq!(fake.tree_at("main", "archive/notes").unwrap(), notes);
}

#[tokio::test]
async fn a_move_that_is_not_a_fast_forward_is_refused() {
    let (fake, base) = fake_with_files().await;
    let api = Api::new(&fake);
    let old = fake.last_commit("main");
    fake.push("main", &[("other.md", b"theirs".to_vec())]);
    let head = fake.last_commit("main");
    let tree = api
        .tree(
            Some(&base),
            json!([{ "path": "mine.md", "mode": "100644", "type": "blob", "content": "mine" }]),
        )
        .await;
    let stale = api.commit(&tree, &old).await;
    let (status, body) = api.move_to(&stale).await;
    assert_eq!(status, 422);
    assert_eq!(body["message"], "Update is not a fast forward");
    assert_eq!(fake.last_commit("main"), head);
    assert_eq!(fake.moves(), [(stale, false)]);
    let fresh = api.commit(&tree, &head).await;
    assert_eq!(api.move_to(&fresh).await.0, 200);
    assert_eq!(fake.last_commit("main"), fresh);
}

#[tokio::test]
async fn protection_and_rulesets_are_reported() {
    let (fake, base) = fake_with_files().await;
    let api = Api::new(&fake);
    let (status, body) = api.get("/branches/main").await;
    assert_eq!(status, 200);
    assert_eq!(body["protected"], false);
    assert_eq!(api.get("/branches/main/protection").await.0, 404);
    assert_eq!(api.get("/rules/branches/main").await.1, json!([]));

    fake.protect("main", FakeRule::PullRequests);
    fake.ruleset("main", FakeRule::Signed);
    fake.ruleset("main", FakeRule::LinearHistory);
    let (_, body) = api.get("/branches/main").await;
    assert_eq!(body["protected"], true);
    let (status, body) = api.get("/branches/main/protection").await;
    assert_eq!(status, 200);
    assert!(body["required_pull_request_reviews"].is_object(), "{body}");
    assert_eq!(body["required_signatures"]["enabled"], false);
    let (_, rules) = api.get("/rules/branches/main").await;
    let types: Vec<&str> = rules
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["required_signatures", "required_linear_history"]);

    let head = fake.last_commit("main");
    let tree = api
        .tree(
            Some(&base),
            json!([{ "path": "mine.md", "mode": "100644", "type": "blob", "content": "mine" }]),
        )
        .await;
    let commit = api.commit(&tree, &head).await;
    let (status, body) = api.move_to(&commit).await;
    assert_eq!(status, 422);
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("Protected branch update failed"),
        "{body}"
    );

    // Linear history and no force pushes are no obstacle to a fast-forward move.
    let other = start_fake_github("octo-org", "docs").await;
    other.commit("main", &[("readme.md", b"hello".to_vec())]);
    other.ruleset("main", FakeRule::LinearHistory);
    other.protect("main", FakeRule::NoForcePush);
    let api = Api::new(&other);
    let base = other.tree_at("main", "").unwrap();
    let tree = api
        .tree(
            Some(&base),
            json!([{ "path": "mine.md", "mode": "100644", "type": "blob", "content": "mine" }]),
        )
        .await;
    let commit = api.commit(&tree, &other.last_commit("main")).await;
    assert_eq!(api.move_to(&commit).await.0, 200);
}

#[tokio::test]
async fn a_push_before_the_move_makes_the_move_refused() {
    let (fake, base) = fake_with_files().await;
    let api = Api::new(&fake);
    let head = fake.last_commit("main");
    let tree = api
        .tree(
            Some(&base),
            json!([{ "path": "mine.md", "mode": "100644", "type": "blob", "content": "mine" }]),
        )
        .await;
    let commit = api.commit(&tree, &head).await;
    fake.push_before_next_move(&[("theirs.md", b"theirs".to_vec())]);
    let (status, body) = api.move_to(&commit).await;
    assert_eq!(status, 422);
    assert_eq!(body["message"], "Update is not a fast forward");
    let theirs = fake.last_commit("main");
    assert_ne!(theirs, head);
    assert_eq!(fake.file_at("main", "theirs.md").unwrap(), b"theirs");
    assert!(fake.file_at("main", "mine.md").is_none());
    let kinds: Vec<String> = fake.content_requests().into_iter().map(|r| r.0).collect();
    assert_eq!(kinds, ["tree", "commit", "ref"]);
}

#[tokio::test]
async fn secondary_limit_answers_403_with_retry_after() {
    let (fake, _) = fake_with_files().await;
    let api = Api::new(&fake);
    fake.secondary_limit_next(30);
    let (status, body, headers) = api
        .send(
            api.http
                .post(format!("{}/git/blobs", api.base))
                .json(&json!({ "content": "x", "encoding": "utf-8" })),
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(headers["retry-after"], "30");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("secondary rate limit")
    );
    // The next request goes through.
    let (status, _) = api
        .post("/git/blobs", json!({ "content": "x", "encoding": "utf-8" }))
        .await;
    assert_eq!(status, 201);
    // Writes to an archived repository are refused.
    fake.archive();
    let (status, body) = api
        .post("/git/blobs", json!({ "content": "x", "encoding": "utf-8" }))
        .await;
    assert_eq!(status, 403);
    assert_eq!(body["message"], "Repository was archived so is read-only.");
    assert_eq!(api.get("").await.1["archived"], true);
}
