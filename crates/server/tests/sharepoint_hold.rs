//! A SharePoint library connected read and write holds every file: the holder fetches each one
//! once the library is switched, after a sync that changed files, and on a timer; it stops while
//! the library is away, and nothing it fetched is evicted. The bytes SharePoint replaces are kept
//! as a version. Against the fake Graph only; every id and secret here is made up.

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
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Config, FakeGraph};
use records::{AwayReason, NewGraphState, NewSource, SourceKind, SourceMode, VersionReason};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::external::{ExternalError, evict, materialise};
use server::graph::GraphBases;
use server::sharepoint_hold::hold_due;
use server::source_sync::sync_once;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    state: AppState,
    library: NodeId,
    drive: String,
    root: String,
    start: OffsetDateTime,
}

impl Env {
    /// A server, the fake Graph with an empty library and the library connected in `mode`.
    async fn new(mode: SourceMode) -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
            config.max_file_bytes = 512 * 1024 * 1024;
        })
        .await;
        let admin = server.admin("Ada Admin").await;
        let state = server.app_state().await;
        state
            .graphs()
            .set_retries_for_tests(1, Duration::from_millis(1));
        let library = common::Site::library(&server).await;
        let drive = fake.add_drive("team", "Documents").unwrap();
        let root = fake.root_id(&drive).unwrap();

        let tenant = Uuid::new_v4();
        let config = fake.config();
        let (status, answer) = call(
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
        assert_eq!(status, StatusCode::OK, "{answer}");
        let (status, answer) = call(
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
        assert_eq!(status, StatusCode::OK, "{answer}");
        let approval: Uuid = answer["id"].as_str().unwrap().parse().unwrap();
        server
            .records_db()
            .connect_graph_source(
                &NewSource {
                    library,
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
        // A connection is made read only; the switch makes it read and write.
        if mode == SourceMode::ReadWrite {
            server
                .records_db()
                .set_source_mode(library, SourceMode::ReadWrite)
                .await
                .unwrap();
        }
        Env {
            server,
            fake,
            admin,
            state,
            library,
            drive,
            root,
            start: OffsetDateTime::now_utc(),
        }
    }

    fn db(&self) -> records::Db {
        self.server.records_db()
    }

    fn file(&self, name: &str, bytes: &[u8]) -> String {
        self.fake
            .add_file(&self.drive, &self.root, name, bytes)
            .unwrap()
    }

    async fn sync(&self, seconds: i64) {
        let _ = sync_once(
            &self.state,
            self.library,
            self.start + time::Duration::seconds(seconds),
        )
        .await
        .unwrap();
    }

    async fn node(&self, path: &str) -> NodeId {
        self.db()
            .source_items(self.library)
            .await
            .unwrap()
            .into_iter()
            .find(|item| item.path == path)
            .unwrap_or_else(|| panic!("no source item at {path}"))
            .node
    }

    async fn holding(&self) -> records::Holding {
        self.db().holding(self.library).await.unwrap()
    }

    fn downloads(&self) -> u64 {
        self.fake.seen().downloads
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
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// `n` bytes that differ from every other `seed`'s.
fn bytes_of(seed: usize, n: usize) -> Vec<u8> {
    let mut out = format!("file {seed}:").into_bytes();
    out.resize(n, b'x');
    out
}

#[tokio::test]
async fn switch_fetches_every_file() {
    let env = Env::new(SourceMode::ReadOnly).await;
    for i in 0..11 {
        env.file(&format!("f{i}.txt"), &bytes_of(i, 40 + i));
    }
    env.sync(1).await;
    env.db()
        .set_source_mode(env.library, SourceMode::ReadWrite)
        .await
        .unwrap();
    let before = env.holding().await;
    assert_eq!((before.files, before.files_held), (11, 0));

    assert_eq!(hold_due(&env.state).await, 11);

    let after = env.holding().await;
    assert_eq!(after.files_held, after.files);
    assert_eq!(after.bytes_held, after.bytes);
    assert_eq!(env.downloads(), 11);
    let (status, answer) = call(
        &env.server,
        &env.admin,
        Method::GET,
        &format!("/api/libraries/{}/source", env.library.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["holding"]["files"], 11, "{answer}");
    assert_eq!(answer["holding"]["files_held"], 11, "{answer}");
    assert_eq!(answer["holding"]["ready"], true, "{answer}");
    // Nothing is left to fetch.
    assert_eq!(hold_due(&env.state).await, 0);
}

#[tokio::test]
async fn a_short_disk_passes_over_large_files_and_says_so() {
    let env = Env::new(SourceMode::ReadOnly).await;
    env.file("big.bin", &bytes_of(1, 4000));
    for i in 0..3 {
        env.file(&format!("small{i}.txt"), &bytes_of(i, 40));
    }
    env.sync(1).await;
    env.db()
        .set_source_mode(env.library, SourceMode::ReadWrite)
        .await
        .unwrap();
    env.state.set_free_bytes_for_tests(Some(1000));

    // Every small file is held whatever order the pass takes them in.
    assert_eq!(hold_due(&env.state).await, 3);

    let (status, answer) = call(
        &env.server,
        &env.admin,
        Method::GET,
        &format!("/api/libraries/{}/source", env.library.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["holding"]["files_held"], 3, "{answer}");
    assert_eq!(answer["holding"]["out_of_room"], true, "{answer}");

    env.state.set_free_bytes_for_tests(None);
    assert_eq!(hold_due(&env.state).await, 1);
    let (_, answer) = call(
        &env.server,
        &env.admin,
        Method::GET,
        &format!("/api/libraries/{}/source", env.library.0),
        None,
    )
    .await;
    assert_eq!(answer["holding"]["out_of_room"], false, "{answer}");
}

#[tokio::test]
async fn a_read_only_library_holds_nothing() {
    let env = Env::new(SourceMode::ReadOnly).await;
    env.file("a.txt", b"alpha");
    env.sync(1).await;
    assert_eq!(hold_due(&env.state).await, 0);
    assert_eq!(env.downloads(), 0);
    let (_, answer) = call(
        &env.server,
        &env.admin,
        Method::GET,
        &format!("/api/libraries/{}/source", env.library.0),
        None,
    )
    .await;
    assert!(answer["holding"].is_null(), "{answer}");
}

#[tokio::test]
async fn changed_file_is_fetched_after_the_sync_not_on_open() {
    let env = Env::new(SourceMode::ReadWrite).await;
    let id = env.file("a.txt", b"first bytes");
    env.file("b.txt", b"other bytes");
    env.sync(1).await;
    assert_eq!(hold_due(&env.state).await, 2);
    assert_eq!(env.downloads(), 2);

    assert!(
        env.fake
            .set_content(&env.drive, &id, b"second bytes, longer")
    );
    env.sync(500).await;
    // The sync alone fetched nothing.
    assert_eq!(env.downloads(), 2);
    assert_eq!(hold_due(&env.state).await, 1);
    assert_eq!(env.downloads(), 3);

    // Before any open, the held bytes are the new ones.
    let node = env.node("a.txt").await;
    let item = env.db().external_item(node).await.unwrap().unwrap();
    assert_eq!(item.sha256, Some(sha(b"second bytes, longer")));
    // And an open serves them without asking SharePoint for them again.
    let ready = materialise(&env.state, node).await.unwrap().unwrap();
    assert_eq!(ready.blob.sha256, sha(b"second bytes, longer"));
    assert_eq!(env.downloads(), 3);
}

#[tokio::test]
async fn replaced_bytes_kept_as_a_version() {
    let env = Env::new(SourceMode::ReadWrite).await;
    let id = env.file("a.txt", b"original bytes");
    env.sync(1).await;
    assert_eq!(hold_due(&env.state).await, 1);
    let node = env.node("a.txt").await;

    assert!(env.fake.set_content(&env.drive, &id, b"changed outside"));
    env.sync(500).await;

    let versions = env.db().versions_of(node).await.unwrap();
    let kept = versions
        .iter()
        .find(|v| v.sha256 == Some(sha(b"original bytes")))
        .unwrap_or_else(|| panic!("no version holds the replaced bytes: {versions:?}"));
    assert_eq!(kept.reason, VersionReason::Replaced);
    assert_eq!(kept.size, b"original bytes".len() as u64);
    // The new bytes are fetched; the old stay kept and counted.
    assert_eq!(hold_due(&env.state).await, 1);
    let held = env.holding().await;
    assert_eq!(held.files_held, held.files);
    assert_eq!(held.version_bytes, b"original bytes".len() as u64);
    assert!(
        env.db()
            .versions_of(node)
            .await
            .unwrap()
            .iter()
            .any(|v| v.sha256 == Some(sha(b"original bytes")))
    );
}

#[tokio::test]
async fn held_files_are_not_evicted_past_the_limit() {
    let env = Env::new(SourceMode::ReadWrite).await;
    env.state.shares().set_cache_max_bytes_for_tests(1024);
    for i in 0..10 {
        env.file(&format!("f{i}.bin"), &bytes_of(i, 1024));
    }
    env.sync(1).await;
    assert_eq!(hold_due(&env.state).await, 10);
    assert_eq!(env.holding().await.bytes_held, 10 * 1024);

    assert_eq!(evict(&env.state).await, 0);
    let held = env.holding().await;
    assert_eq!((held.files, held.files_held), (10, 10));
}

#[tokio::test]
async fn large_file_limit_is_max_file_not_half_cache() {
    // Read and write: a 600-byte file with a 1 KiB cache is listed and held.
    let env = Env::new(SourceMode::ReadWrite).await;
    env.state.shares().set_cache_max_bytes_for_tests(1024);
    env.file("big.bin", &bytes_of(1, 600));
    env.sync(1).await;
    let node = env.node("big.bin").await;
    assert_eq!(hold_due(&env.state).await, 1);
    let ready = materialise(&env.state, node).await.unwrap().unwrap();
    assert_eq!(ready.blob.sha256, sha(&bytes_of(1, 600)));

    // Read only: the same file is still too large for half of that cache.
    let only = Env::new(SourceMode::ReadOnly).await;
    only.file("big.bin", &bytes_of(1, 600));
    only.sync(1).await;
    only.state.shares().set_cache_max_bytes_for_tests(1024);
    let node = only.node("big.bin").await;
    assert!(matches!(
        materialise(&only.state, node).await,
        Err(ExternalError::TooLarge)
    ));
}

#[tokio::test]
async fn away_stops_the_pass_and_loses_nothing() {
    let env = Env::new(SourceMode::ReadWrite).await;
    for i in 0..3 {
        env.file(&format!("f{i}.txt"), &bytes_of(i, 30));
    }
    env.sync(1).await;
    assert!(
        env.db()
            .set_away(
                env.library,
                AwayReason::Unreachable,
                OffsetDateTime::now_utc()
            )
            .await
            .unwrap()
    );

    assert_eq!(hold_due(&env.state).await, 0);
    assert_eq!(env.downloads(), 0);
    assert_eq!(env.holding().await.files_held, 0);

    assert!(env.db().clear_away(env.library).await.unwrap());
    assert_eq!(hold_due(&env.state).await, 3);
    let held = env.holding().await;
    assert_eq!((held.files, held.files_held), (3, 3));
}

#[tokio::test]
async fn a_file_that_fails_is_left_for_the_next_pass() {
    let env = Env::new(SourceMode::ReadWrite).await;
    let bad = env.file("a-bad.txt", b"will fail");
    env.file("b-good.txt", b"will hold");
    env.sync(1).await;
    assert!(env.fake.download_fault(
        &env.drive,
        &bad,
        Some(fake_graph::DownloadFault::WrongBytes)
    ));
    assert_eq!(hold_due(&env.state).await, 1);
    assert_eq!(env.holding().await.files_held, 1);
    assert!(env.fake.download_fault(&env.drive, &bad, None));
    assert_eq!(hold_due(&env.state).await, 1);
    assert_eq!(env.holding().await.files_held, 2);
}
