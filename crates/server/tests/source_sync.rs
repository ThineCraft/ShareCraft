//! The sync engine against the fake GitHub: a connected library mirrors its branch as folders
//! and files, a change on the branch becomes new versions, moves and recycle-bin entries, and a
//! sync that fails while reading changes nothing.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;
#[path = "../../../xtask/src/fake_icap.rs"]
#[allow(dead_code)]
mod fake_icap;

use std::time::Duration;

use collab_core::ids::{DocId, NodeId};
use common::fake_github::{AUTHOR_NAME, FakeGithub};
use common::{
    FileClient, TIMEOUT, TestServer, TestUser, spawn_server_config,
    spawn_server_config_without_workers, start_fake_github,
};
use records::{
    LinkKind, NewSource, NodeKind, Principal, SourceKind, SourceMode, SourceState, SourceStatus,
    external_tag,
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::github::git_blob_id;
use server::source::{EntryKind, TreeEntry};
use server::source_sync::{SyncError, SyncReport, recover_stale_syncs, sync_once, token_context};
use server::tree::{self, TreeOp};
use sqlx::Connection;
use time::OffsetDateTime;

const OWNER: &str = "octo-org";
const REPO: &str = "docs";

/// A server whose library is connected to the fake's `octo-org/docs` branch `main`.
struct Env {
    server: TestServer,
    fake: FakeGithub,
    admin: TestUser,
    library: NodeId,
    state: AppState,
}

impl Env {
    /// A public repository, the whole of it mirrored.
    async fn new() -> Env {
        Env::connected(None, "").await
    }

    /// A repository readable only with `token` when given, its `folder` mirrored.
    async fn connected(token: Option<&str>, folder: &str) -> Env {
        let fake = start_fake_github(OWNER, REPO).await;
        let origin = fake.origin();
        let server = spawn_server_config(|c| c.github_api = origin).await;
        let admin = server.admin("Ada Admin").await;
        let library = common::Site::library(&server).await;
        let state = server.app_state().await;
        let db = server.records_db();
        let token = match token {
            Some(token) => {
                fake.require_token(token);
                Some(
                    state
                        .secret_store()
                        .put(&db, token.as_bytes(), &token_context(library))
                        .await
                        .unwrap(),
                )
            }
            None => None,
        };
        db.connect_source(&NewSource {
            library,
            kind: SourceKind::Github,
            owner: OWNER.to_owned(),
            repo: REPO.to_owned(),
            branch: "main".to_owned(),
            folder: folder.to_owned(),
            location: None,
            mode: SourceMode::ReadOnly,
            token,
            poll_seconds: 300,
            connected_by: admin.id,
        })
        .await
        .unwrap();
        Env {
            server,
            fake,
            admin,
            library,
            state,
        }
    }

    async fn sync(&self) -> Result<Option<SyncReport>, SyncError> {
        sync_once(&self.state, self.library, OffsetDateTime::now_utc()).await
    }

    /// Syncs, failing the test unless the library changed.
    async fn synced(&self) -> SyncReport {
        self.sync().await.unwrap().expect("the library changed")
    }

    async fn status(&self) -> SourceStatus {
        self.server
            .records_db()
            .source_of(self.library)
            .await
            .unwrap()
            .unwrap()
            .1
    }

    /// The live items of the folder `parent`: (name, id, kind).
    async fn children(&self, parent: NodeId) -> Vec<(String, NodeId, String)> {
        let (status, page) = call(
            &self.server,
            &self.admin,
            Method::GET,
            &format!("/api/nodes/{}/children", parent.0),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["name"].as_str().unwrap().to_owned(),
                    NodeId(item["id"].as_str().unwrap().parse().unwrap()),
                    item["kind"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    /// The node at `path` in the library, if it is live there.
    async fn find(&self, path: &str) -> Option<NodeId> {
        let mut at = self.library;
        for name in path.split('/') {
            at = self
                .children(at)
                .await
                .into_iter()
                .find(|(n, _, _)| n == name)?
                .1;
        }
        Some(at)
    }

    async fn node_at(&self, path: &str) -> NodeId {
        self.find(path)
            .await
            .unwrap_or_else(|| panic!("{path} is not in the library"))
    }

    /// Whether the node `id` is in the recycle bin (deleted, not purged).
    async fn in_bin(&self, id: NodeId) -> bool {
        self.server
            .records_db()
            .node(id)
            .await
            .unwrap()
            .is_some_and(|node| node.deleted)
    }

    /// Bob, signed in, a viewer of the library.
    async fn viewer(&self) -> TestUser {
        let bob = self.server.user("Bob Viewer").await;
        self.server
            .records_db()
            .set_node_access(
                self.admin.id,
                self.library,
                Principal::User(bob.id),
                Some("viewer"),
            )
            .await
            .unwrap();
        bob
    }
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
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, body)
}

/// The status and bytes of a download of `doc` as `user`.
async fn download(server: &TestServer, user: &TestUser, doc: NodeId) -> (StatusCode, Vec<u8>) {
    let response = server
        .http(Some(user))
        .get(server.url(&format!("/api/docs/{}/content", doc.0)))
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.bytes().await.unwrap().to_vec())
}

/// `(path, text)` pairs as the fake commits them.
fn files<'a>(list: &[(&'a str, &str)]) -> Vec<(&'a str, Vec<u8>)> {
    list.iter()
        .map(|(path, text)| (*path, text.as_bytes().to_vec()))
        .collect()
}

#[tokio::test]
async fn first_sync_creates_folders_and_files_with_the_right_bytes() {
    let env = Env::new().await;
    let tree = files(&[
        ("README.md", "# Docs\n"),
        ("guide/intro.md", "Hello from the guide.\n"),
        ("guide/deep/notes.txt", "Deep notes.\n"),
        ("empty.txt", ""),
    ]);
    let commit = env.fake.commit("main", &tree);
    let report = env.synced().await;
    assert_eq!(report.commit, commit.sha);
    assert_eq!(report.added, 4);
    assert_eq!((report.changed, report.removed, report.moved), (0, 0, 0));
    assert_eq!(
        report.bytes,
        tree.iter().map(|(_, b)| b.len() as u64).sum::<u64>()
    );

    let bob = env.viewer().await;
    for (path, bytes) in &tree {
        let id = env.node_at(path).await;
        let (status, got) = download(&env.server, &bob, id).await;
        if bytes.is_empty() {
            assert!(status.is_success(), "{path}: {status}");
        } else {
            assert_eq!(status, StatusCode::OK, "{path}");
        }
        assert_eq!(&got, bytes, "{path}");
    }
    let guide = env.children(env.node_at("guide").await).await;
    assert!(guide.iter().any(|(n, _, k)| n == "deep" && k == "folder"));

    let status = env.status().await;
    assert_eq!(status.state, SourceState::Ok);
    assert_eq!(status.last_commit.as_deref(), Some(commit.sha.as_str()));
    assert_eq!(status.files, 4);
    assert!(status.last_synced_at.is_some());
    assert!(status.etag.is_some());

    // Each revision says where it came from: the person who connected the library, the commit
    // and its GitHub author.
    let readme = env.node_at("README.md").await;
    let stored = env
        .server
        .store()
        .read(DocId(readme.0), None)
        .unwrap()
        .unwrap();
    let credited = &stored.meta.contributors[0];
    assert_eq!(credited.id, env.admin.id.0.to_string());
    assert!(
        credited.name.contains(&commit.sha[..7]),
        "{}",
        credited.name
    );
    assert!(credited.name.contains(AUTHOR_NAME), "{}", credited.name);
    assert!(credited.name.starts_with("Ada Admin"), "{}", credited.name);
}

#[tokio::test]
async fn second_sync_with_no_change_makes_one_conditional_request_and_no_blob_requests() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("a.md", "A"), ("b/c.md", "C")]));
    env.synced().await;
    let before = |what| env.fake.count(what);
    let (commits, trees, blobs, tarballs) = (
        before("commits"),
        before("trees"),
        before("blobs"),
        before("tarball"),
    );
    assert_eq!(env.sync().await, Ok(None));
    assert_eq!(env.fake.count("commits"), commits + 1);
    assert_eq!(env.fake.count("commits_not_modified"), 1);
    assert_eq!(env.fake.count("trees"), trees);
    assert_eq!(env.fake.count("blobs"), blobs);
    assert_eq!(env.fake.count("tarball"), tarballs);
    let status = env.status().await;
    assert_eq!(status.state, SourceState::Ok);
    assert_eq!(status.files, 2);
}

#[tokio::test]
async fn recorded_commit_without_an_etag_skips_the_tree_request() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("a.md", "A"), ("b/c.md", "C")]));
    env.synced().await;

    let db = env.server.records_db();
    let mut status = env.status().await;
    status.etag = None;
    db.set_source_status(env.library, &status).await.unwrap();
    let trees = env.fake.count("trees");

    assert_eq!(env.sync().await, Ok(None));
    assert_eq!(env.fake.count("commits_not_modified"), 0);
    assert_eq!(env.fake.count("trees"), trees);
}

#[tokio::test]
async fn disabled_connector_is_reported_before_a_truncated_tree() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("one.md", "1"), ("two.md", "2")]));
    let other_admin = env.server.admin("Grace Admin").await;
    env.server
        .records_db()
        .set_disabled(other_admin.id, env.admin.id, true)
        .await
        .unwrap();
    env.fake.force_truncate_trees();
    let trees = env.fake.count("trees");

    let failed = env.sync().await;
    assert!(
        matches!(&failed, Err(SyncError::NotConnected(message)) if message.contains("person who connected")),
        "{failed:?}"
    );
    assert_eq!(env.fake.count("trees"), trees);
}

#[tokio::test]
async fn an_edited_file_becomes_a_new_version_of_the_same_document() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("notes/plan.md", "first draft")]));
    env.synced().await;
    let id = env.node_at("notes/plan.md").await;

    env.fake
        .commit("main", &files(&[("notes/plan.md", "second draft")]));
    let report = env.synced().await;
    assert_eq!((report.added, report.changed), (0, 1));
    assert_eq!(env.node_at("notes/plan.md").await, id);
    // Git holds both versions at once; the database's index follows the file session.
    assert_eq!(env.server.doc_commits(DocId(id.0)).len(), 2);
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while env.server.records_revisions(DocId(id.0)).await.len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the new version was not indexed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, bytes) = download(&env.server, &env.admin, id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"second draft");
}

#[tokio::test]
async fn a_deleted_file_goes_to_the_recycle_bin_and_its_empty_folder_is_removed() {
    let env = Env::new().await;
    env.fake.commit(
        "main",
        &files(&[("keep.md", "kept"), ("old/gone.md", "going")]),
    );
    env.synced().await;
    let gone = env.node_at("old/gone.md").await;
    let folder = env.node_at("old").await;
    let keep = env.node_at("keep.md").await;

    env.fake.commit("main", &files(&[("keep.md", "kept")]));
    let report = env.synced().await;
    assert_eq!(report.removed, 1);
    assert!(env.in_bin(gone).await, "the file is in the recycle bin");
    assert!(env.in_bin(folder).await, "its empty folder is removed");
    assert!(!env.in_bin(keep).await);
    assert_eq!(env.find("old").await, None);
    let items = env
        .server
        .records_db()
        .source_items(env.library)
        .await
        .unwrap();
    assert_eq!(
        items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(),
        ["keep.md"]
    );
    assert_eq!(env.status().await.files, 1);
}

#[tokio::test]
async fn a_moved_file_keeps_its_node_and_its_permissions() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("drafts/report.md", "the report")]));
    env.synced().await;
    let id = env.node_at("drafts/report.md").await;
    let carol = env.server.user("Carol").await;
    env.server
        .records_db()
        .set_node_access(env.admin.id, id, Principal::User(carol.id), Some("viewer"))
        .await
        .unwrap();
    assert_eq!(download(&env.server, &carol, id).await.0, StatusCode::OK);

    env.fake
        .commit("main", &files(&[("final/report-final.md", "the report")]));
    let report = env.synced().await;
    assert_eq!(report.moved, 1);
    assert_eq!((report.added, report.removed), (0, 0));
    assert_eq!(env.node_at("final/report-final.md").await, id);
    assert_eq!(env.find("drafts").await, None);
    let (status, bytes) = download(&env.server, &carol, id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"the report");
    // Only the one version: a move is not a new version.
    assert_eq!(env.server.records_revisions(DocId(id.0)).await.len(), 1);
}

#[tokio::test]
async fn many_changes_use_one_tarball_and_few_use_blob_requests() {
    let env = Env::new().await;
    let many: Vec<(String, String)> = (0..25)
        .map(|n| (format!("pages/page-{n:02}.md"), format!("page {n}")))
        .collect();
    let list: Vec<(&str, &str)> = many.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    env.fake.commit("main", &files(&list));
    let report = env.synced().await;
    assert_eq!(report.added, 25);
    assert_eq!(env.fake.count("tarball"), 1);
    assert_eq!(env.fake.count("blobs"), 0);
    let id = env.node_at("pages/page-07.md").await;
    assert_eq!(download(&env.server, &env.admin, id).await.1, b"page 7");

    let mut edited = list.clone();
    edited[3].1 = "page 3, edited";
    edited[4].1 = "page 4, edited";
    env.fake.commit("main", &files(&edited));
    let report = env.synced().await;
    assert_eq!(report.changed, 2);
    assert_eq!(env.fake.count("tarball"), 1);
    assert_eq!(env.fake.count("blobs"), 2);
    let id = env.node_at("pages/page-03.md").await;
    assert_eq!(
        download(&env.server, &env.admin, id).await.1,
        b"page 3, edited"
    );
}

#[tokio::test]
async fn a_corrupt_blob_fails_the_sync_and_changes_nothing() {
    let env = Env::new().await;
    env.fake.commit("main", &files(&[("a.md", "version one")]));
    let first = env.synced().await;
    let a = env.node_at("a.md").await;

    env.fake.commit(
        "main",
        &files(&[("a.md", "version two"), ("b.md", "a new file")]),
    );
    env.fake.corrupt_blob(&git_blob_id(b"a new file"));
    let failed = env.sync().await;
    assert!(
        matches!(&failed, Err(SyncError::Failed(m)) if m.contains("did not match")),
        "{failed:?}"
    );
    assert_eq!(download(&env.server, &env.admin, a).await.1, b"version one");
    assert_eq!(env.find("b.md").await, None);
    assert_eq!(env.server.records_revisions(DocId(a.0)).await.len(), 1);
    let status = env.status().await;
    assert_eq!(status.state, SourceState::Failed);
    assert_eq!(status.last_commit.as_deref(), Some(first.commit.as_str()));
    assert!(status.last_error.unwrap().contains("did not match"));
}

#[tokio::test]
async fn a_truncated_tree_keeps_existing_files_and_reports_it() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("one.md", "1"), ("two.md", "2")]));
    let first = env.synced().await;
    let one = env.node_at("one.md").await;
    let two = env.node_at("two.md").await;

    env.fake.commit("main", &files(&[("one.md", "1")]));
    env.fake.force_truncate_trees();
    let failed = env.sync().await;
    assert!(matches!(failed, Err(SyncError::Failed(_))), "{failed:?}");
    assert!(!env.in_bin(one).await && !env.in_bin(two).await);
    let status = env.status().await;
    assert_eq!(status.state, SourceState::Failed);
    assert!(
        status
            .last_error
            .as_deref()
            .unwrap()
            .contains("too many files"),
        "{:?}",
        status.last_error
    );
    assert_eq!(status.last_commit.as_deref(), Some(first.commit.as_str()));
    assert_eq!(status.files, 2);
}

#[tokio::test]
async fn a_repository_over_the_cap_fails_before_writing() {
    let env = Env::new().await;
    let db = env.server.records_db();
    db.set_setting(env.admin.id, "source_max_files", json!(2))
        .await
        .unwrap();
    env.fake.commit(
        "main",
        &files(&[("a.md", "a"), ("b.md", "b"), ("c.md", "c")]),
    );
    let failed = env.sync().await;
    assert!(
        matches!(&failed, Err(SyncError::Failed(m)) if m.contains("3 files")),
        "{failed:?}"
    );
    assert!(env.children(env.library).await.is_empty());
    assert_eq!(env.fake.count("blobs") + env.fake.count("tarball"), 0);

    // The byte cap too.
    db.set_setting(env.admin.id, "source_max_files", json!(100))
        .await
        .unwrap();
    db.set_setting(env.admin.id, "source_max_bytes", json!(2))
        .await
        .unwrap();
    let failed = env.sync().await;
    assert!(
        matches!(&failed, Err(SyncError::Failed(m)) if m.contains("bytes")),
        "{failed:?}"
    );
    assert!(env.children(env.library).await.is_empty());
    assert_eq!(env.status().await.state, SourceState::Failed);
}

#[tokio::test]
async fn sync_ignores_the_site_quota() {
    let env = Env::new().await;
    let site = env
        .server
        .records_db()
        .node(env.library)
        .await
        .unwrap()
        .unwrap()
        .site;
    let (status, body) = call(
        &env.server,
        &env.admin,
        Method::PUT,
        &format!("/api/sites/{}/quota", site.0),
        Some(json!({ "bytes": 1 })),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    env.fake.commit(
        "main",
        &files(&[
            ("big.md", "far more than one byte"),
            ("more.md", "and more"),
        ]),
    );
    let report = env.synced().await;
    assert_eq!(report.added, 2);
    let id = env.node_at("big.md").await;
    assert_eq!(
        download(&env.server, &env.admin, id).await.1,
        b"far more than one byte"
    );
    assert_eq!(
        env.server.records_db().site_usage(site).await.unwrap().used,
        0
    );

    env.fake.commit(
        "main",
        &files(&[
            ("big.md", "a later version that is larger still"),
            ("more.md", "and more"),
        ]),
    );
    assert_eq!(env.synced().await.changed, 1);
    assert_eq!(
        env.server.records_db().site_usage(site).await.unwrap().used,
        0
    );

    let (status, ordinary) = call(
        &env.server,
        &env.admin,
        Method::POST,
        &format!("/api/sites/{}/libraries", site.0),
        Some(json!({ "name": "Ordinary" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{ordinary}");
    let ordinary: &str = ordinary["id"].as_str().unwrap();
    let upload = |name: &'static str| {
        env.server
            .http(Some(&env.admin))
            .post(env.server.url("/api/docs/upload"))
            .query(&[("parent", ordinary), ("name", name)])
            .body(vec![b'x'])
            .send()
    };
    assert_eq!(
        upload("one.txt").await.unwrap().status(),
        StatusCode::CREATED
    );
    assert_eq!(
        upload("two.txt").await.unwrap().status(),
        StatusCode::INSUFFICIENT_STORAGE
    );
}

#[tokio::test]
async fn blocked_file_types_are_hidden_and_counted() {
    let env = Env::new().await;
    let (status, body) = call(
        &env.server,
        &env.admin,
        Method::PATCH,
        &format!("/api/libraries/{}", env.library.0),
        Some(json!({ "blocked_types": [".exe"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    env.fake.commit(
        "main",
        &files(&[("setup.exe", "MZ binary"), ("readme.md", "read me")]),
    );
    let report = env.synced().await;
    assert_eq!(report.added, 1);
    assert_eq!(report.hidden.policy, 1);
    let names: Vec<String> = env
        .children(env.library)
        .await
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    assert_eq!(names, ["readme.md"]);
    assert_eq!(env.status().await.hidden, 1);
}

#[tokio::test]
async fn the_scan_gate_applies() {
    let env = Env::new().await;
    let scanner = fake_icap::FakeIcap::start(
        "127.0.0.1:0".parse().unwrap(),
        fake_icap::Behaviour::default(),
    )
    .unwrap();
    let (status, body) = call(
        &env.server,
        &env.admin,
        Method::PUT,
        "/api/settings/scanner",
        Some(json!({ "scanner_url": scanner.url() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut infected = b"Quarterly report\n".to_vec();
    infected.extend_from_slice(&fake_icap::eicar());
    infected.extend_from_slice(b"\nend of report\n");
    env.fake.commit(
        "main",
        &[
            ("report.txt", infected.clone()),
            ("clean.md", b"nothing to see".to_vec()),
        ],
    );
    env.synced().await;
    let report = env.node_at("report.txt").await;
    let clean = env.node_at("clean.md").await;
    // Held until scanned, then the infected file stays withheld and the clean one is served.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (status, bytes) = download(&env.server, &env.admin, clean).await;
        if status == StatusCode::OK {
            assert_eq!(bytes, b"nothing to see");
            break;
        }
        assert_eq!(status, StatusCode::LOCKED);
        assert!(tokio::time::Instant::now() < deadline, "never scanned");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sha: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&infected).into();
    loop {
        let info = env.server.records_db().scan_state(&sha).await.unwrap();
        if info.is_some_and(|i| i.state == records::ScanState::Infected) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never found infected"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        download(&env.server, &env.admin, report).await.0,
        StatusCode::LOCKED
    );
}

#[tokio::test]
async fn a_second_sync_at_the_same_time_returns_none() {
    let env = Env::new().await;
    env.fake.commit("main", &files(&[("slow.md", "slow")]));
    env.fake.hold_open_blob_bodies();
    let state = env.state.clone();
    let library = env.library;
    let first =
        tokio::spawn(async move { sync_once(&state, library, OffsetDateTime::now_utc()).await });
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while env.fake.count("blobs") == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the first sync never read"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(env.sync().await, Ok(None));
    assert_eq!(env.status().await.state, SourceState::Syncing);
    first.abort();
}

#[tokio::test]
async fn events_carry_counts_but_no_token() {
    const TOKEN: &str = "ghp_planted_token_1";
    let env = Env::connected(Some(TOKEN), "").await;
    let commit = env
        .fake
        .commit("main", &files(&[("a.md", "a"), ("b/c.md", "c")]));
    env.synced().await;
    assert!(
        env.fake
            .last_headers()
            .get("authorization")
            .is_some_and(|v| v.to_str().unwrap().ends_with(TOKEN))
    );
    let db = env.server.records_db();
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let synced = loop {
        let events = db.events_of_kind("source.synced").await.unwrap();
        if let Some(event) = events.into_iter().next() {
            break event;
        }
        assert!(tokio::time::Instant::now() < deadline, "no source.synced");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(synced.detail["added"], 2);
    assert_eq!(synced.detail["commit"], &commit.sha[..7]);

    // A failure whose answer echoes the token.
    env.fake.commit("main", &files(&[("a.md", "a, edited")]));
    env.fake.fail_next(500);
    let failed = env.sync().await;
    assert!(matches!(failed, Err(SyncError::Failed(_))), "{failed:?}");
    let reason = loop {
        let events = db.events_of_kind("source.failed").await.unwrap();
        if let Some(event) = events.into_iter().next() {
            break event.detail["reason"].as_str().unwrap().to_owned();
        }
        assert!(tokio::time::Instant::now() < deadline, "no source.failed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(!reason.contains(TOKEN));

    let mut conn = sqlx::PgConnection::connect(&env.server.db.url())
        .await
        .unwrap();
    let details: Vec<String> = sqlx::query_scalar("select detail::text from events")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert!(!details.is_empty());
    for detail in details {
        assert!(!detail.contains(TOKEN), "{detail}");
    }
    let rows: Vec<String> =
        sqlx::query_scalar("select row_to_json(s)::text from library_sources s")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    for row in rows {
        assert!(!row.contains(TOKEN), "{row}");
    }
    assert!(!format!("{failed:?}").contains(TOKEN));
}

#[tokio::test]
async fn case_collision_numbers_both_names_and_downloads_the_right_content() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("a.md", "lower"), ("A.md", "upper")]));
    let report = env.synced().await;
    assert_eq!(report.added, 2);
    assert_eq!(report.hidden.renamed, 2);
    let mut names: Vec<String> = env
        .children(env.library)
        .await
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    names.sort();
    assert_eq!(names, ["A (1).md", "a (2).md"]);
    let upper = env.node_at("A (1).md").await;
    let lower = env.node_at("a (2).md").await;
    assert_eq!(download(&env.server, &env.admin, upper).await.1, b"upper");
    assert_eq!(download(&env.server, &env.admin, lower).await.1, b"lower");
}

#[tokio::test]
async fn a_later_literal_collision_name_does_not_take_the_existing_files_identity() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("A.md", "upper"), ("a.md", "lower")]));
    env.synced().await;
    let upper = env.node_at("A (1).md").await;
    let lower = env.node_at("a (2).md").await;

    env.fake.commit(
        "main",
        &files(&[
            ("A.md", "upper"),
            ("a.md", "lower"),
            ("a (2).md", "literal"),
        ]),
    );
    env.synced().await;

    assert_eq!(env.node_at("A (1).md").await, upper);
    assert_eq!(env.node_at("a (3).md").await, lower);
    assert_eq!(download(&env.server, &env.admin, lower).await.1, b"lower");
    let literal = env.node_at("a (2).md").await;
    assert_ne!(literal, lower);
    assert_eq!(
        download(&env.server, &env.admin, literal).await.1,
        b"literal"
    );
}

#[tokio::test]
async fn a_growing_collision_group_renumbers_existing_nodes_without_losing_access_or_links() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("A.md", "upper"), ("a.md", "lower")]));
    env.synced().await;
    let upper = env.node_at("A (1).md").await;
    let lower = env.node_at("a (2).md").await;
    let carol = env.server.user("Carol").await;
    let db = env.server.records_db();
    db.set_node_access(
        env.admin.id,
        upper,
        Principal::User(carol.id),
        Some("viewer"),
    )
    .await
    .unwrap();
    let (link, _) = db
        .create_link(env.admin.id, lower, LinkKind::SignedIn, "viewer", None)
        .await
        .unwrap();

    env.fake.commit(
        "main",
        &files(&[("A.MD", "new first"), ("A.md", "upper"), ("a.md", "lower")]),
    );
    let report = env.synced().await;

    assert_eq!(report.hidden.renamed, 3);
    assert_eq!(env.node_at("A (2).md").await, upper);
    assert_eq!(env.node_at("a (3).md").await, lower);
    assert_eq!(download(&env.server, &carol, upper).await.1, b"upper");
    assert_eq!(db.link(link.id).await.unwrap().unwrap().node, lower);
}

#[tokio::test]
async fn a_shrinking_collision_group_returns_the_survivor_to_its_plain_name() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("A.md", "upper"), ("a.md", "lower")]));
    env.synced().await;
    let survivor = env.node_at("a (2).md").await;

    env.fake.commit("main", &files(&[("a.md", "lower")]));
    let report = env.synced().await;

    assert_eq!(report.hidden.renamed, 0);
    assert_eq!(env.node_at("a.md").await, survivor);
    assert_eq!(
        download(&env.server, &env.admin, survivor).await.1,
        b"lower"
    );
}

#[tokio::test]
async fn collision_names_are_deterministic_across_changed_syncs() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("A.md", "upper"), ("a.md", "lower")]));
    env.synced().await;
    let upper = env.node_at("A (1).md").await;
    let lower = env.node_at("a (2).md").await;

    env.fake.commit(
        "main",
        &files(&[("A.md", "upper"), ("a.md", "lower edited"), ("z.md", "z")]),
    );
    env.synced().await;

    assert_eq!(env.node_at("A (1).md").await, upper);
    assert_eq!(env.node_at("a (2).md").await, lower);
    assert_eq!(
        download(&env.server, &env.admin, lower).await.1,
        b"lower edited"
    );
}

#[tokio::test]
async fn a_folder_of_the_repository_is_mirrored_alone() {
    let env = Env::connected(None, "docs").await;
    env.fake.commit(
        "main",
        &files(&[
            ("README.md", "outside"),
            ("docs/index.md", "inside"),
            ("docs/api/calls.md", "deeper"),
        ]),
    );
    let report = env.synced().await;
    assert_eq!(report.added, 2);
    assert_eq!(env.find("README.md").await, None);
    let id = env.node_at("api/calls.md").await;
    assert_eq!(download(&env.server, &env.admin, id).await.1, b"deeper");
}

#[tokio::test]
async fn a_sync_left_syncing_is_recovered_after_fifteen_minutes() {
    let env = Env::new().await;
    let db = env.server.records_db();
    let now = OffsetDateTime::now_utc();
    let mut status = env.status().await;
    status.state = SourceState::Syncing;
    status.last_checked_at = Some(now - time::Duration::minutes(5));
    db.set_source_status(env.library, &status).await.unwrap();
    // A sync only five minutes old may still be running.
    let before = now - server::source_sync::STALE_SYNC;
    assert_eq!(recover_stale_syncs(&env.state, before).await, 0);
    assert!(db.due_sources(now, 10).await.unwrap().is_empty());

    status.last_checked_at = Some(now - time::Duration::minutes(20));
    db.set_source_status(env.library, &status).await.unwrap();
    assert_eq!(recover_stale_syncs(&env.state, before).await, 1);
    assert_eq!(env.status().await.state, SourceState::Connecting);
    assert_eq!(db.due_sources(now, 10).await.unwrap(), [env.library]);

    // And a sync of a library left `syncing` runs: it holds the lock, so nothing else syncs it.
    status.last_checked_at = Some(now);
    db.set_source_status(env.library, &status).await.unwrap();
    env.fake.commit("main", &files(&[("a.md", "a")]));
    assert_eq!(env.synced().await.added, 1);
    assert_eq!(env.status().await.state, SourceState::Ok);
}

#[tokio::test]
async fn items_left_unrecorded_by_a_crash_are_adopted_not_duplicated() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("folder/a.md", "a"), ("b.md", "b")]));
    env.synced().await;
    let a = env.node_at("folder/a.md").await;
    let folder = env.node_at("folder").await;
    let db = env.server.records_db();
    // As if the sync had stopped after making them but before recording them.
    db.remove_source_items(env.library, &[a, folder])
        .await
        .unwrap();
    let mut status = env.status().await;
    status.last_commit = None;
    status.etag = None;
    db.set_source_status(env.library, &status).await.unwrap();

    env.fake.commit(
        "main",
        &files(&[("folder/a.md", "a, edited"), ("b.md", "b")]),
    );
    env.synced().await;
    assert_eq!(env.node_at("folder/a.md").await, a);
    assert_eq!(env.node_at("folder").await, folder);
    assert_eq!(env.children(env.library).await.len(), 2);
    assert_eq!(download(&env.server, &env.admin, a).await.1, b"a, edited");
    let items = db.source_items(env.library).await.unwrap();
    assert_eq!(items.len(), 3);
}

/// Changes the tree as `env`'s administrator, outside the sync. Through the tree functions,
/// as a repair or another server would: the API refuses changes in a connected library.
async fn outside(env: &Env, op: TreeOp) {
    let admin = env
        .server
        .records_db()
        .user(env.admin.id)
        .await
        .unwrap()
        .unwrap();
    tree::apply(&env.state, &admin, op).await.unwrap();
}

/// Deletes `id` to the recycle bin as `env`'s administrator, outside the sync.
async fn delete_outside(env: &Env, id: NodeId) {
    outside(env, TreeOp::Delete { id }).await;
}

#[tokio::test]
async fn a_file_moved_out_of_a_viewers_folder_ends_their_session() {
    let env = Env::new().await;
    env.fake.commit(
        "main",
        &files(&[("shared/sheet.xlsx", "cells"), ("private/keep.md", "kept")]),
    );
    env.synced().await;
    let shared = env.node_at("shared").await;
    let sheet = env.node_at("shared/sheet.xlsx").await;
    let bob = env.server.user("Bob").await;
    env.server
        .records_db()
        .set_node_access(
            env.admin.id,
            shared,
            Principal::User(bob.id),
            Some("viewer"),
        )
        .await
        .unwrap();
    let mut session = FileClient::connect_as(&env.server, DocId(sheet.0), &bob).await;

    env.fake.commit(
        "main",
        &files(&[("private/sheet.xlsx", "cells"), ("private/keep.md", "kept")]),
    );
    assert_eq!(env.synced().await.moved, 1);
    assert_eq!(env.node_at("private/sheet.xlsx").await, sheet);
    // Bob may not see where it went: his open session ends, as for a move made by hand.
    session
        .pump_until(|c| c.removed.is_some() || c.closed)
        .await;
    assert_eq!(
        download(&env.server, &bob, sheet).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_folder_replaced_by_a_file_of_its_name_syncs() {
    let env = Env::new().await;
    env.fake.commit(
        "main",
        &files(&[("docs/a.md", "a"), ("docs/b.md", "b"), ("keep.md", "k")]),
    );
    env.synced().await;
    let a = env.node_at("docs/a.md").await;
    let folder = env.node_at("docs").await;

    env.fake
        .commit("main", &files(&[("docs", "now a file"), ("keep.md", "k")]));
    let report = env.synced().await;
    assert_eq!((report.added, report.removed), (1, 2));
    assert!(env.in_bin(a).await && env.in_bin(folder).await);
    let docs = env.node_at("docs").await;
    assert_ne!(docs, folder);
    assert_eq!(
        download(&env.server, &env.admin, docs).await.1,
        b"now a file"
    );
    assert_eq!(env.sync().await, Ok(None));
}

#[tokio::test]
async fn a_file_moved_onto_the_name_of_a_gone_folder_syncs() {
    let env = Env::new().await;
    env.fake.commit(
        "main",
        &files(&[("X/note.md", "the note"), ("keep.md", "k")]),
    );
    env.synced().await;
    let note = env.node_at("X/note.md").await;
    let folder = env.node_at("X").await;

    // The folder goes and its one file takes its name, in another case.
    env.fake
        .commit("main", &files(&[("x", "the note"), ("keep.md", "k")]));
    let report = env.synced().await;
    assert_eq!(report.moved, 1);
    assert!(env.in_bin(folder).await);
    assert_eq!(env.node_at("x").await, note);
    assert_eq!(download(&env.server, &env.admin, note).await.1, b"the note");
    assert_eq!(env.sync().await, Ok(None));
}

#[tokio::test]
async fn a_move_and_rename_does_not_collide_at_the_destination() {
    let env = Env::new().await;
    env.fake.commit(
        "main",
        &files(&[("a/x.md", "moving"), ("b/x.md", "staying")]),
    );
    env.synced().await;
    let moving = env.node_at("a/x.md").await;
    let staying = env.node_at("b/x.md").await;

    env.fake.commit(
        "main",
        &files(&[("b/y.md", "moving"), ("b/x.md", "staying")]),
    );
    assert_eq!(env.synced().await.moved, 1);
    assert_eq!(env.node_at("b/y.md").await, moving);
    assert_eq!(env.node_at("b/x.md").await, staying);
    assert_eq!(
        download(&env.server, &env.admin, staying).await.1,
        b"staying"
    );
    assert_eq!(env.find("a").await, None);
    assert_eq!(env.sync().await, Ok(None));
}

#[tokio::test]
async fn an_interrupted_move_is_repaired_after_the_branch_reverts() {
    const DIRTY: &str = "sharecraft:applied-in-part";
    let env = Env::new().await;
    let original = env
        .fake
        .commit("main", &files(&[("old/a.md", "a"), ("keep.md", "k")]));
    env.synced().await;
    let file = env.node_at("old/a.md").await;
    let new_parent = NodeId(uuid::Uuid::new_v4());
    outside(
        &env,
        TreeOp::Create {
            parent: Some(env.library),
            kind: NodeKind::Folder,
            name: "new".into(),
            id: new_parent,
        },
    )
    .await;
    outside(
        &env,
        TreeOp::Move {
            id: file,
            parent: new_parent,
        },
    )
    .await;
    assert_eq!(env.node_at("new/a.md").await, file);

    env.fake.reset_branch("main", &original.sha);
    let mut status = env.status().await;
    status.etag = Some(DIRTY.into());
    env.server
        .records_db()
        .set_source_status(env.library, &status)
        .await
        .unwrap();

    env.synced().await;
    assert_eq!(env.node_at("old/a.md").await, file);
    assert_eq!(env.find("new/a.md").await, None);
    assert_ne!(env.status().await.etag.as_deref(), Some(DIRTY));
}

#[tokio::test]
async fn nodes_deleted_outside_the_sync_come_back() {
    let env = Env::new().await;
    env.fake.commit(
        "main",
        &files(&[
            ("loose.md", "loose"),
            ("dir/inner.md", "inner"),
            ("other.md", "o"),
        ]),
    );
    env.synced().await;
    delete_outside(&env, env.node_at("loose.md").await).await;
    delete_outside(&env, env.node_at("dir").await).await;

    env.fake.commit(
        "main",
        &files(&[
            ("loose.md", "loose"),
            ("dir/inner.md", "inner"),
            ("other.md", "o"),
            ("new.md", "new"),
        ]),
    );
    env.synced().await;
    let loose = env.node_at("loose.md").await;
    assert_eq!(download(&env.server, &env.admin, loose).await.1, b"loose");
    let inner = env.node_at("dir/inner.md").await;
    assert_eq!(download(&env.server, &env.admin, inner).await.1, b"inner");
    assert!(env.find("new.md").await.is_some());
    let items = env
        .server
        .records_db()
        .source_items(env.library)
        .await
        .unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(env.sync().await, Ok(None));
}

#[tokio::test]
async fn a_failed_fetch_leaves_source_items_untouched() {
    let env = Env::new().await;
    env.fake
        .commit("main", &files(&[("a.md", "a"), ("b.md", "b")]));
    env.synced().await;
    delete_outside(&env, env.node_at("a.md").await).await;
    let db = env.server.records_db();
    let before = db.source_items(env.library).await.unwrap();

    env.fake.commit(
        "main",
        &files(&[("a.md", "a, edited"), ("b.md", "b"), ("c.md", "c")]),
    );
    let c = git_blob_id(b"c");
    env.fake.corrupt_blob(&c);
    assert!(matches!(env.sync().await, Err(SyncError::Failed(_))));
    assert_eq!(db.source_items(env.library).await.unwrap(), before);

    env.fake.corrupt_blob(&c); // back as it was
    env.synced().await;
    let a = env.node_at("a.md").await;
    assert_eq!(download(&env.server, &env.admin, a).await.1, b"a, edited");
}

#[tokio::test]
async fn a_force_push_back_after_a_half_applied_sync_syncs_again() {
    let env = Env::new().await;
    let first = env.fake.commit("main", &files(&[("a.md", "one")]));
    env.synced().await;
    let a = env.node_at("a.md").await;
    // Something not from the repository holds a name the next commit needs.
    outside(
        &env,
        TreeOp::Create {
            parent: Some(env.library),
            kind: NodeKind::Folder,
            name: "new.md".to_owned(),
            id: NodeId(uuid::Uuid::new_v4()),
        },
    )
    .await;
    env.fake
        .commit("main", &files(&[("a.md", "two"), ("new.md", "new")]));
    let failed = env.sync().await;
    assert!(matches!(failed, Err(SyncError::Failed(_))), "{failed:?}");
    // Applied as far as it went: the edit is in.
    assert_eq!(download(&env.server, &env.admin, a).await.1, b"two");

    env.fake.reset_branch("main", &first.sha);
    let report = env.synced().await;
    assert_eq!(report.changed, 1);
    assert_eq!(download(&env.server, &env.admin, a).await.1, b"one");
}

#[tokio::test]
async fn hidden_files_do_not_push_their_siblings_to_a_suffix() {
    let env = Env::new().await;
    let (status, body) = call(
        &env.server,
        &env.admin,
        Method::PATCH,
        &format!("/api/libraries/{}", env.library.0),
        Some(json!({ "max_file_bytes": 5 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    env.fake
        .commit("main", &files(&[("A.md", "far too long"), ("a.md", "ok")]));
    let report = env.synced().await;
    assert_eq!(report.hidden.too_big, 1);
    assert_eq!(report.hidden.renamed, 0);
    let names: Vec<String> = env
        .children(env.library)
        .await
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    assert_eq!(names, ["a.md"]);
}

// Items the store names by an identity of its own (SharePoint's driveItem id), through a
// scripted listing: no connected store gives identities yet.

#[cfg(windows)]
const NAMED_ROOT: &str = r"C:\approved";
#[cfg(not(windows))]
const NAMED_ROOT: &str = "/approved";

struct Named {
    server: TestServer,
    admin: TestUser,
    library: NodeId,
    state: AppState,
}

impl Named {
    async fn new() -> Self {
        let server = spawn_server_config_without_workers(|_| {}).await;
        let admin = server.admin("Ada Admin").await;
        let library = common::Site::library(&server).await;
        let state = server.app_state().await;
        let db = server.records_db();
        db.set_setting(admin.id, records::SHARE_ROOTS, json!([NAMED_ROOT]))
            .await
            .unwrap();
        db.connect_source(&NewSource {
            library,
            kind: SourceKind::Share,
            owner: String::new(),
            repo: String::new(),
            branch: String::new(),
            folder: String::new(),
            location: Some(NAMED_ROOT.to_owned()),
            mode: SourceMode::ReadOnly,
            token: None,
            poll_seconds: 60,
            connected_by: admin.id,
        })
        .await
        .unwrap();
        Self {
            server,
            admin,
            library,
            state,
        }
    }

    async fn sync(&self, entries: Vec<TreeEntry>) -> Result<Option<SyncReport>, SyncError> {
        self.state
            .sources()
            .script_listing_for_tests(self.library, entries);
        sync_once(&self.state, self.library, OffsetDateTime::now_utc()).await
    }

    async fn synced(&self, entries: Vec<TreeEntry>) -> SyncReport {
        self.sync(entries)
            .await
            .unwrap()
            .expect("the listing changed")
    }

    /// The node recorded at `path`.
    async fn at(&self, path: &str) -> NodeId {
        self.server
            .records_db()
            .source_items(self.library)
            .await
            .unwrap()
            .into_iter()
            .find(|item| item.path == path)
            .unwrap_or_else(|| panic!("nothing recorded at {path}"))
            .node
    }

    async fn node(&self, id: NodeId) -> records::Node {
        self.server.records_db().node(id).await.unwrap().unwrap()
    }

    async fn live_children(&self, parent: NodeId) -> Vec<String> {
        let mut names: Vec<String> = self
            .server
            .records_db()
            .live_children(parent)
            .await
            .unwrap()
            .into_iter()
            .map(|node| node.name)
            .collect();
        names.sort();
        names
    }

    async fn admin_user(&self) -> records::User {
        self.server
            .records_db()
            .user(self.admin.id)
            .await
            .unwrap()
            .unwrap()
    }
}

fn named_file(path: &str, id: &str, size: u64) -> TreeEntry {
    TreeEntry {
        path: path.to_owned(),
        kind: EntryKind::File,
        sha: external_tag(size, 1_000),
        size,
        remote_id: Some(id.to_owned()),
    }
}

fn named_dir(path: &str, id: &str) -> TreeEntry {
    TreeEntry {
        path: path.to_owned(),
        kind: EntryKind::Dir,
        sha: String::new(),
        size: 0,
        remote_id: Some(id.to_owned()),
    }
}

#[tokio::test]
async fn a_renamed_folder_keeps_its_node_and_everything_in_it() {
    let env = Named::new().await;
    env.synced(vec![
        named_dir("docs", "D"),
        named_file("docs/a.txt", "A", 1),
        named_dir("docs/sub", "S"),
        named_file("docs/sub/b.txt", "B", 2),
    ])
    .await;
    let (d, a, s, b) = (
        env.at("docs").await,
        env.at("docs/a.txt").await,
        env.at("docs/sub").await,
        env.at("docs/sub/b.txt").await,
    );
    let report = env
        .synced(vec![
            named_dir("guide", "D"),
            named_file("guide/a.txt", "A", 1),
            named_dir("guide/sub", "S"),
            named_file("guide/sub/b.txt", "B", 2),
        ])
        .await;
    assert_eq!((report.added, report.removed, report.moved), (0, 0, 1));
    assert_eq!(env.at("guide").await, d);
    assert_eq!(env.at("guide/a.txt").await, a);
    assert_eq!(env.at("guide/sub").await, s);
    assert_eq!(env.at("guide/sub/b.txt").await, b);
    assert_eq!(env.node(d).await.name, "guide");
    assert_eq!(env.node(a).await.parent, Some(d));
    assert_eq!(env.node(b).await.parent, Some(s));
    assert_eq!(env.live_children(env.library).await, ["guide"]);
    // Nothing is left to do.
    assert!(
        env.sync(vec![
            named_dir("guide", "D"),
            named_file("guide/a.txt", "A", 1),
            named_dir("guide/sub", "S"),
            named_file("guide/sub/b.txt", "B", 2),
        ])
        .await
        .unwrap()
        .is_none()
    );
}

#[tokio::test]
async fn two_files_that_swap_names_keep_their_nodes() {
    let env = Named::new().await;
    env.synced(vec![
        named_file("a.txt", "1", 1),
        named_file("b.txt", "2", 2),
    ])
    .await;
    let (one, two) = (env.at("a.txt").await, env.at("b.txt").await);
    env.synced(vec![
        named_file("a.txt", "2", 2),
        named_file("b.txt", "1", 1),
    ])
    .await;
    assert_eq!(env.at("a.txt").await, two);
    assert_eq!(env.at("b.txt").await, one);
    assert_eq!(env.node(one).await.name, "b.txt");
    assert_eq!(env.node(two).await.name, "a.txt");
}

#[tokio::test]
async fn a_file_and_a_folder_moved_into_a_new_folder_keep_their_nodes() {
    let env = Named::new().await;
    env.synced(vec![
        named_file("x.txt", "X", 1),
        named_dir("f", "F"),
        named_file("f/y.txt", "Y", 2),
    ])
    .await;
    let (x, f, y) = (
        env.at("x.txt").await,
        env.at("f").await,
        env.at("f/y.txt").await,
    );
    // A new folder takes the moved folder's old name too.
    env.synced(vec![
        named_dir("f", "G"),
        named_file("f/z.txt", "Z", 3),
        named_dir("n", "N"),
        named_file("n/x.txt", "X", 1),
        named_dir("n/f", "F"),
        named_file("n/f/y.txt", "Y", 2),
    ])
    .await;
    let n = env.at("n").await;
    assert_eq!(env.at("n/x.txt").await, x);
    assert_eq!(env.at("n/f").await, f);
    assert_eq!(env.at("n/f/y.txt").await, y);
    assert_eq!(env.node(x).await.parent, Some(n));
    assert_eq!(env.node(f).await.parent, Some(n));
    assert_eq!(env.node(f).await.name, "f");
    assert_eq!(env.node(y).await.parent, Some(f));
    assert_ne!(env.at("f").await, f);
    assert_eq!(env.live_children(env.library).await, ["f", "n"]);
}

#[tokio::test]
async fn a_rename_onto_the_name_of_a_deleted_file_takes_it_at_once() {
    let env = Named::new().await;
    env.synced(vec![
        named_file("a.txt", "1", 1),
        named_file("b.txt", "2", 2),
    ])
    .await;
    let (one, two) = (env.at("a.txt").await, env.at("b.txt").await);
    // a.txt deleted, then b.txt renamed a.txt.
    let listing = vec![named_file("a.txt", "2", 2)];
    env.synced(listing.clone()).await;
    assert!(env.node(one).await.deleted);
    assert_eq!(env.at("a.txt").await, two);
    assert_eq!(env.node(two).await.name, "a.txt");
    // And the next syncs have nothing left to do.
    assert!(env.sync(listing.clone()).await.unwrap().is_none());
    assert!(env.sync(listing).await.unwrap().is_none());
}

#[tokio::test]
async fn folders_moved_around_each_other_make_no_cycle() {
    let env = Named::new().await;
    env.synced(vec![
        named_dir("y", "Y"),
        named_dir("y/x", "X"),
        named_file("y/x/f.txt", "F", 1),
    ])
    .await;
    let (y, x, f) = (
        env.at("y").await,
        env.at("y/x").await,
        env.at("y/x/f.txt").await,
    );
    // A new folder n; x moved into it, then y into x.
    env.synced(vec![
        named_dir("n", "N"),
        named_dir("n/x", "X"),
        named_dir("n/x/y", "Y"),
        named_file("n/x/y/f.txt", "F", 1),
    ])
    .await;
    let n = env.at("n").await;
    assert_eq!(env.node(x).await.parent, Some(n));
    assert_eq!(env.node(y).await.parent, Some(x));
    assert_eq!(env.node(f).await.parent, Some(y));
    assert_eq!(env.live_children(env.library).await, ["n"]);
}

#[tokio::test]
async fn a_folder_recorded_but_not_moved_is_moved_later_and_never_remade() {
    let env = Named::new().await;
    env.synced(vec![named_dir("a", "A"), named_file("a/x.txt", "X", 1)])
        .await;
    let (a, x) = (env.at("a").await, env.at("a/x.txt").await);
    // The folder has its own permissions.
    let db = env.server.records_db();
    assert!(db.break_inheritance(env.admin.id, a).await.unwrap());
    // Something else holds the name the folder is renamed to, so the sync stops part way.
    let admin = env.admin_user().await;
    let blocker = NodeId(uuid::Uuid::new_v4());
    tree::apply(
        &env.state,
        &admin,
        TreeOp::Create {
            parent: Some(env.library),
            kind: NodeKind::Folder,
            name: "b".to_owned(),
            id: blocker,
        },
    )
    .await
    .unwrap();
    let renamed = vec![named_dir("b", "A"), named_file("b/x.txt", "X", 1)];
    assert!(env.sync(renamed.clone()).await.is_err());
    tree::apply(&env.state, &admin, TreeOp::Delete { id: blocker })
        .await
        .unwrap();
    // The next sync finishes the same move: the folder is never lost and made again.
    env.synced(renamed).await;
    assert_eq!(env.at("b").await, a);
    assert_eq!(env.at("b/x.txt").await, x);
    let folder = env.node(a).await;
    assert_eq!(folder.name, "b");
    assert!(!folder.deleted);
    assert!(folder.unique_scope, "the folder keeps its own permissions");
    assert_eq!(env.node(x).await.parent, Some(a));
    assert_eq!(env.live_children(env.library).await, ["b"]);
}

#[tokio::test]
async fn a_folder_replaced_by_another_at_its_path_gets_a_new_node() {
    let env = Named::new().await;
    env.synced(vec![
        named_dir("docs", "A"),
        named_file("docs/a.txt", "X", 1),
    ])
    .await;
    let a = env.at("docs").await;
    let db = env.server.records_db();
    assert!(db.break_inheritance(env.admin.id, a).await.unwrap());
    // The store's docs was deleted and another docs made in its place.
    env.synced(vec![
        named_dir("docs", "B"),
        named_file("docs/b.txt", "Y", 2),
    ])
    .await;
    let b = env.at("docs").await;
    assert_ne!(b, a, "the new folder is another node");
    let folder = env.node(b).await;
    assert!(
        !folder.unique_scope,
        "the old folder's permissions do not cover it"
    );
    assert!(env.node(a).await.deleted);
    assert_eq!(env.live_children(b).await, ["b.txt"]);
    assert_eq!(env.live_children(env.library).await, ["docs"]);
}

#[tokio::test]
async fn an_item_recorded_without_identity_keeps_its_node_and_gains_it() {
    let env = Named::new().await;
    let unnamed = |entry: TreeEntry| TreeEntry {
        remote_id: None,
        ..entry
    };
    env.synced(vec![
        unnamed(named_dir("docs", "D")),
        unnamed(named_file("docs/a.txt", "A", 1)),
    ])
    .await;
    let (d, a) = (env.at("docs").await, env.at("docs/a.txt").await);
    let named = vec![named_dir("docs", "D"), named_file("docs/a.txt", "A", 1)];
    env.synced(named.clone()).await;
    assert_eq!(env.at("docs").await, d);
    assert_eq!(env.at("docs/a.txt").await, a);
    let ids: Vec<Option<String>> = env
        .server
        .records_db()
        .source_items(env.library)
        .await
        .unwrap()
        .into_iter()
        .map(|item| item.remote_id)
        .collect();
    assert!(ids.iter().all(Option::is_some), "{ids:?}");
    // Nothing is left to do, and nothing fails.
    assert!(env.sync(named.clone()).await.unwrap().is_none());
    assert!(env.sync(named).await.unwrap().is_none());
}

#[tokio::test]
async fn what_moves_out_of_a_folder_a_file_replaces_is_not_binned_with_it() {
    let env = Named::new().await;
    env.synced(vec![
        named_dir("f.md", "F"),
        named_file("f.md/x.txt", "X", 1),
    ])
    .await;
    let (f, x) = (env.at("f.md").await, env.at("f.md/x.txt").await);
    // The folder is deleted, a file takes its name, and x.txt moves into a new folder.
    env.synced(vec![
        named_file("f.md", "Z", 3),
        named_dir("n", "N"),
        named_file("n/x.txt", "X", 1),
    ])
    .await;
    let n = env.at("n").await;
    assert_eq!(env.at("n/x.txt").await, x);
    let moved = env.node(x).await;
    assert!(!moved.deleted);
    assert_eq!(moved.parent, Some(n));
    assert!(env.node(f).await.deleted);
    assert_eq!(env.live_children(env.library).await, ["f.md", "n"]);
}

#[tokio::test]
async fn a_folder_replaced_inside_a_renamed_folder_never_stalls() {
    let env = Named::new().await;
    env.synced(vec![
        named_dir("p", "P"),
        named_dir("p/docs", "A"),
        named_file("p/docs/a.txt", "X", 1),
    ])
    .await;
    let (p, a) = (env.at("p").await, env.at("p/docs").await);
    let db = env.server.records_db();
    assert!(db.break_inheritance(env.admin.id, a).await.unwrap());
    // p renamed q, and its docs deleted and made again, between two polls.
    let listing = vec![
        named_dir("q", "P"),
        named_dir("q/docs", "B"),
        named_file("q/docs/b.txt", "Y", 2),
    ];
    env.synced(listing.clone()).await;
    assert_eq!(env.at("q").await, p);
    let b = env.at("q/docs").await;
    assert_ne!(b, a, "the new folder is another node");
    assert!(!env.node(b).await.unique_scope);
    assert_eq!(env.node(b).await.parent, Some(p));
    assert!(env.node(a).await.deleted);
    assert_eq!(env.live_children(p).await, ["docs"]);
    assert_eq!(env.live_children(b).await, ["b.txt"]);
    // The next poll forgets the record of a.txt, binned with the old folder; none fails.
    env.sync(listing.clone()).await.unwrap();
    assert!(env.sync(listing).await.unwrap().is_none());
}

#[tokio::test]
async fn a_file_replacing_a_folder_inside_a_renamed_folder_never_stalls() {
    let env = Named::new().await;
    env.synced(vec![
        named_dir("p", "P"),
        named_dir("p/d.md", "A"),
        named_file("p/d.md/a.txt", "X", 1),
    ])
    .await;
    let (p, a) = (env.at("p").await, env.at("p/d.md").await);
    let listing = vec![named_dir("q", "P"), named_file("q/d.md", "Z", 3)];
    env.synced(listing.clone()).await;
    assert_eq!(env.at("q").await, p);
    let z = env.at("q/d.md").await;
    assert_ne!(z, a);
    assert_eq!(env.node(z).await.parent, Some(p));
    assert!(env.node(a).await.deleted);
    assert_eq!(env.live_children(p).await, ["d.md"]);
    // The next poll forgets the record of a.txt, binned with the old folder; none fails.
    env.sync(listing.clone()).await.unwrap();
    assert!(env.sync(listing).await.unwrap().is_none());
}
