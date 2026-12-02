//! The fake GitHub's write side, checked with plain HTTP, and (from Task 2) the client's write
//! calls against it. Against the fake only.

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
use server::github::{
    BranchRules, GitMode, GithubClient, GithubError, NewCommit, RepoRef, TreeChange, TreeTo,
};
use server::secrets::Secret;
use time::OffsetDateTime;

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

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> (u16, Value, reqwest::header::HeaderMap) {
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
        .post(
            "/git/blobs",
            json!({ "content": "aGkgdGhlcmU=", "encoding": "base64" }),
        )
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

// ---- The client's write calls (Task 2) ----

fn client_for(fake: &FakeGithub) -> (GithubClient, RepoRef, Secret) {
    (
        GithubClient::new(&fake.origin()).unwrap(),
        RepoRef::parse("octo-org/docs").unwrap(),
        Secret::new(TOKEN),
    )
}

#[tokio::test]
async fn create_blob_tree_commit_and_move() {
    let (fake, base) = fake_with_files().await;
    let (client, repo, token) = client_for(&fake);
    let blob = client
        .create_blob(&repo, &token, b"new bytes")
        .await
        .unwrap();
    assert_eq!(blob, server::github::git_blob_id(b"new bytes"));
    let notes = fake.tree_at("main", "notes").unwrap();
    let tree = client
        .create_tree(
            &repo,
            &token,
            &base,
            &[
                TreeChange {
                    path: "readme.md".into(),
                    mode: GitMode::File,
                    to: TreeTo::Blob(blob.clone()),
                },
                TreeChange {
                    path: "small.txt".into(),
                    mode: GitMode::File,
                    to: TreeTo::Inline("small".into()),
                },
                TreeChange {
                    path: "run.sh".into(),
                    mode: GitMode::Executable,
                    to: TreeTo::Inline("#!/bin/sh\n".into()),
                },
                TreeChange {
                    path: "notes".into(),
                    mode: GitMode::Folder,
                    to: TreeTo::Remove,
                },
                TreeChange {
                    path: "archive/notes".into(),
                    mode: GitMode::Folder,
                    to: TreeTo::Tree(notes),
                },
            ],
        )
        .await
        .unwrap();
    let head = fake.last_commit("main");
    let commit = client
        .create_commit(
            &repo,
            &token,
            &NewCommit {
                message: "Update readme.md\n\nEdited-in: ShareCraft\nShareCraft-Person: Ada",
                tree: &tree,
                parent: &head,
                author_name: "Ada",
                author_email: "0123abcd@users.sharecraft.invalid",
            },
        )
        .await
        .unwrap();
    // Nothing on the branch until it moves.
    assert_eq!(fake.last_commit("main"), head);
    client
        .move_branch(&repo, &token, "main", &commit)
        .await
        .unwrap();
    assert_eq!(fake.last_commit("main"), commit);
    let top = &fake.commits_on("main")[0];
    assert_eq!(top.author_name, "Ada");
    assert_eq!(top.author_email, "0123abcd@users.sharecraft.invalid");
    assert_eq!(top.parent.as_deref(), Some(head.as_str()));
    assert_eq!(
        top.paths,
        [
            "archive/notes/a.md",
            "archive/notes/deep/b.md",
            "readme.md",
            "run.sh",
            "small.txt"
        ]
    );
    assert_eq!(fake.file_at("main", "readme.md").unwrap(), b"new bytes");
    assert_eq!(fake.mode_at("main", "run.sh").as_deref(), Some("100755"));
}

#[tokio::test]
async fn move_branch_never_forces() {
    let (fake, base) = fake_with_files().await;
    let (client, repo, token) = client_for(&fake);
    let old = fake.last_commit("main");
    fake.push("main", &[("theirs.md", b"theirs".to_vec())]);
    let commit = client
        .create_commit(
            &repo,
            &token,
            &NewCommit {
                message: "Mine",
                tree: &base,
                parent: &old,
                author_name: "Ada",
                author_email: "0123abcd@users.sharecraft.invalid",
            },
        )
        .await
        .unwrap();
    assert_eq!(
        client.move_branch(&repo, &token, "main", &commit).await,
        Err(GithubError::NotFastForward)
    );
    assert!(fake.moves().iter().all(|(_, force)| !force));
    let body = fake.last_headers();
    assert!(body.contains_key("authorization"));
}

#[tokio::test]
async fn write_errors_map() {
    let (fake, _) = fake_with_files().await;
    let (client, repo, token) = client_for(&fake);
    fake.refuse_write_next(401);
    assert_eq!(
        client.create_blob(&repo, &token, b"x").await,
        Err(GithubError::Unauthorized)
    );
    fake.refuse_write_next(403);
    assert_eq!(
        client.create_blob(&repo, &token, b"x").await,
        Err(GithubError::Forbidden)
    );
    fake.refuse_write_next(422);
    assert_eq!(
        client.create_blob(&repo, &token, b"x").await,
        Err(GithubError::Rejected(server::github::REJECTED))
    );
    fake.secondary_limit_next(30);
    let before = OffsetDateTime::now_utc();
    match client.create_blob(&repo, &token, b"x").await {
        Err(GithubError::SecondaryLimit { retry_at }) => {
            assert!(retry_at >= before + time::Duration::seconds(29));
            assert!(retry_at <= OffsetDateTime::now_utc() + time::Duration::seconds(31));
        }
        other => panic!("{other:?}"),
    }
    fake.protect("main", FakeRule::PullRequests);
    let head = fake.last_commit("main");
    assert_eq!(
        client.move_branch(&repo, &token, "main", &head).await,
        Err(GithubError::Protected)
    );
    fake.archive();
    assert_eq!(
        client.create_blob(&repo, &token, b"x").await,
        Err(GithubError::Archived)
    );
    assert_eq!(
        client.move_branch(&repo, &token, "gone", &head).await,
        Err(GithubError::Archived)
    );
}

#[tokio::test]
async fn no_token_in_any_error() {
    let (fake, _) = fake_with_files().await;
    let (client, repo, token) = client_for(&fake);
    let mut errors = Vec::new();
    for status in [401, 403, 422, 500] {
        fake.refuse_write_next(status);
        errors.push(client.create_blob(&repo, &token, b"x").await.unwrap_err());
    }
    fake.fail_next(502);
    errors.push(client.create_blob(&repo, &token, b"x").await.unwrap_err());
    fake.secondary_limit_next(5);
    errors.push(client.create_blob(&repo, &token, b"x").await.unwrap_err());
    errors.push(
        client
            .move_branch(&repo, &token, "nope", &"a".repeat(40))
            .await
            .unwrap_err(),
    );
    errors.extend([
        GithubError::Forbidden,
        GithubError::NotFastForward,
        GithubError::Archived,
        GithubError::Protected,
    ]);
    let address = fake.addr.to_string();
    for error in errors {
        let text = error.to_string();
        assert!(!text.contains(TOKEN), "{text}");
        assert!(!text.contains(&address), "{text}");
        assert!(!text.contains("127.0.0.1"), "{text}");
    }
}

#[tokio::test]
async fn branch_rules_reads_protection_and_rulesets() {
    let (fake, _) = fake_with_files().await;
    let (client, repo, token) = client_for(&fake);
    let none = client.branch_rules(&repo, &token, "main").await.unwrap();
    assert_eq!(none, BranchRules::default());
    assert_eq!(none.obstacle(), None);
    assert_eq!(
        client.branch_rules(&repo, &token, "gone").await,
        Err(GithubError::NotFound)
    );
    for (rule, ruleset, words) in [
        (FakeRule::PullRequests, false, "requires pull requests"),
        (FakeRule::StatusChecks, false, "requires status checks"),
        (FakeRule::Signed, false, "requires signed commits"),
        (FakeRule::PushLimited, false, "limits who may push"),
        (FakeRule::PullRequests, true, "requires pull requests"),
        (FakeRule::StatusChecks, true, "requires status checks"),
        (FakeRule::Signed, true, "requires signed commits"),
        (FakeRule::PushLimited, true, "limits who may push"),
    ] {
        let fake = start_fake_github("octo-org", "docs").await;
        fake.commit("main", &[("readme.md", b"hello".to_vec())]);
        if ruleset {
            fake.ruleset("main", rule);
        } else {
            fake.protect("main", rule);
        }
        let (client, repo, token) = client_for(&fake);
        let rules = client.branch_rules(&repo, &token, "main").await.unwrap();
        assert_eq!(rules.obstacle(), Some(words), "{rule:?} {ruleset}");
    }
    let fake = start_fake_github("octo-org", "docs").await;
    fake.commit("main", &[("readme.md", b"hello".to_vec())]);
    fake.protect("main", FakeRule::LinearHistory);
    fake.protect("main", FakeRule::NoForcePush);
    fake.ruleset("main", FakeRule::LinearHistory);
    fake.ruleset("main", FakeRule::NoForcePush);
    let (client, repo, token) = client_for(&fake);
    let rules = client.branch_rules(&repo, &token, "main").await.unwrap();
    assert_eq!(rules.obstacle(), None);
}
