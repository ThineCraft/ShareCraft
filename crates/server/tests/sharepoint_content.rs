//! SharePoint files are read on first use: the item is asked of Graph, its bytes are downloaded
//! from the address Graph gave (with no token), streamed into the content store with SHA-256 and
//! QuickXorHash worked out together, checked against the hash SharePoint reported, scanned and
//! cached. A cut stream is tried again; bytes that do not check out are never cached. Against
//! the fake Graph and the fake scanner only; every id and secret here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;
#[path = "../../../xtask/src/fake_icap.rs"]
#[allow(dead_code)]
mod fake_icap;

mod common;

use std::time::Duration;

use collab_core::ids::NodeId;
use common::{TIMEOUT, TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Config, DownloadFault, FakeGraph, ItemFault, Then};
use fake_icap::{Behaviour, FakeIcap, eicar};
use records::{
    ExternalItem, NewGraphState, NewSource, SCANNER_URL, ScanState, SourceKind, SourceMode,
    Unavailable,
};
use reqwest::{Method, StatusCode};
use revisions::{BlobRef, Content};
use serde_json::{Value, json};
use server::AppState;
use server::external::{ExternalError, Ready, materialise};
use server::graph::GraphBases;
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
    approval: Uuid,
    drive: String,
    root: String,
    start: OffsetDateTime,
}

impl Env {
    /// A server, the fake Graph with an empty library, a tenant and the library approved and
    /// connected (read-only, all of it).
    async fn new() -> Env {
        let env = Env::with_connection(None, false).await;
        env.sync(0).await;
        env
    }

    async fn with_connection(folder_id: Option<&str>, show_restricted: bool) -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
            config.max_file_bytes = 512 * 1024 * 1024;
        })
        .await;
        let admin = server.admin("Ada Admin").await;
        let state = server.app_state().await;
        // A request that cannot be sent is given up at once, not after minutes of back-off.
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
                    folder_id: folder_id.map(str::to_owned),
                    show_restricted,
                },
            )
            .await
            .unwrap();
        Env {
            server,
            fake,
            admin,
            state,
            library,
            approval,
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

    /// Syncs as of `seconds` after the test started.
    async fn sync(&self, seconds: i64) {
        let _ = sync_once(
            &self.state,
            self.library,
            self.start + time::Duration::seconds(seconds),
        )
        .await
        .unwrap();
    }

    async fn item(&self, path: &str) -> ExternalItem {
        let source = self
            .db()
            .source_items(self.library)
            .await
            .unwrap()
            .into_iter()
            .find(|item| item.path == path)
            .unwrap_or_else(|| panic!("no source item at {path}"));
        self.db().external_item(source.node).await.unwrap().unwrap()
    }

    async fn node(&self, path: &str) -> NodeId {
        self.item(path).await.node
    }

    async fn read(&self, path: &str) -> Result<Ready, ExternalError> {
        let node = self.node(path).await;
        materialise(&self.state, node)
            .await
            .map(|ready| ready.expect("external content"))
    }

    async fn ready(&self, path: &str) -> Ready {
        match self.read(path).await {
            Ok(ready) => ready,
            Err(error) => panic!("reading {path} answered {error:?}"),
        }
    }

    /// The error a read of `path` answered.
    async fn refused(&self, path: &str) -> ExternalError {
        match self.read(path).await {
            Ok(_) => panic!("reading {path} was not refused"),
            Err(error) => error,
        }
    }

    fn bytes(&self, ready: &Ready) -> Vec<u8> {
        self.server
            .blobs()
            .read_all(&Content::Blob(ready.blob))
            .unwrap()
    }

    async fn cached_bytes(&self) -> u64 {
        self.db().cached_bytes().await.unwrap()
    }

    /// Requests for one item the fake answered so far.
    fn item_requests(&self) -> usize {
        self.fake
            .log()
            .iter()
            .filter(|entry| {
                entry.method == "GET"
                    && entry.path.contains("/items/")
                    && !entry.path.ends_with("/permissions")
            })
            .count()
    }

    fn downloads(&self) -> u64 {
        self.fake.seen().downloads
    }

    async fn read_at(&self, node: NodeId) -> Option<OffsetDateTime> {
        sqlx::query_scalar("select read_at from source_items where node_id = $1")
            .bind(node.0)
            .fetch_one(self.db().test_pool())
            .await
            .unwrap()
    }

    /// Every event, last error and hidden detail recorded, as text.
    async fn recorded_text(&self) -> String {
        let events: Vec<Value> = sqlx::query_scalar("select detail from events order by id")
            .fetch_all(self.db().test_pool())
            .await
            .unwrap();
        let status = self.db().source_of(self.library).await.unwrap().unwrap().1;
        format!(
            "{events:?} {:?} {}",
            status.last_error, status.hidden_detail
        )
    }

    /// The paths of the downloads the fake served, which is all that is ever in one address.
    fn download_paths(&self) -> Vec<String> {
        self.fake
            .log()
            .into_iter()
            .map(|entry| entry.path)
            .filter(|path| path.starts_with("/download/"))
            .collect()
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

async fn wait_scan_row(db: &records::Db, bytes: &[u8]) {
    let digest = sha(bytes);
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        if db.scan_state(&digest).await.unwrap().is_some() {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "scan row timed out");
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn first_open_reads_once_then_cache() {
    let env = Env::new().await;
    env.file("report.txt", b"quarterly");
    env.sync(1).await;
    let before = env.item("report.txt").await;
    assert_eq!(before.kind, SourceKind::SharePoint);
    assert_eq!(before.sha256, None);

    let first = env.ready("report.txt").await;
    assert_eq!(env.bytes(&first), b"quarterly");
    assert_eq!(first.blob, BlobRef::of(b"quarterly"));
    assert_eq!(first.revision, before.revision);
    assert_eq!(env.item_requests(), 1);
    assert_eq!(env.downloads(), 1);
    let item = env.item("report.txt").await;
    assert_eq!(item.sha256, Some(sha(b"quarterly")));
    assert!(env.read_at(item.node).await.is_some());
    assert_eq!(env.cached_bytes().await, 9);
    assert_eq!(env.fake.seen().download_token_faults, 0);
    drop(first);

    // The second read asks Graph about the item, finds the tag unchanged and serves the cache.
    let second = env.ready("report.txt").await;
    assert_eq!(env.bytes(&second), b"quarterly");
    assert_eq!(env.item_requests(), 2);
    assert_eq!(env.downloads(), 1);
}

#[tokio::test]
async fn sha256_matches_bytes() {
    // Bigger than one piece of a download, and not a round size.
    let bytes: Vec<u8> = (0..300_007_u32).map(|n| (n % 251) as u8).collect();
    let env = Env::new().await;
    env.file("big.bin", &bytes);
    env.sync(1).await;
    let before = env.item("big.bin").await;
    assert_eq!(
        before.tag,
        format!("q{}-{}", bytes.len(), server::quickxor::hash_bytes(&bytes))
    );

    let ready = env.ready("big.bin").await;

    assert_eq!(ready.blob, BlobRef::of(&bytes));
    assert_eq!(ready.blob.sha256, sha(&bytes));
    assert_eq!(env.bytes(&ready), bytes);
    assert_eq!(env.item("big.bin").await.sha256, Some(sha(&bytes)));
}

#[tokio::test]
async fn quickxor_mismatch_is_refused_and_not_cached() {
    let env = Env::new().await;
    let id = env.file("report.txt", b"quarterly");
    env.sync(1).await;
    env.fake
        .download_fault(&env.drive, &id, Some(DownloadFault::WrongBytes));
    let wrong: Vec<u8> = b"quarterly".iter().map(|byte| byte ^ 0x55).collect();

    assert_eq!(env.refused("report.txt").await, ExternalError::Failed);

    assert_eq!(env.downloads(), 1);
    assert_eq!(env.cached_bytes().await, 0);
    assert_eq!(env.item("report.txt").await.sha256, None);
    assert!(
        env.server
            .blobs()
            .read_all(&Content::Blob(BlobRef::of(&wrong)))
            .is_err(),
        "the wrong bytes were kept"
    );
    // The right bytes, when they come, are read and kept.
    env.fake.download_fault(&env.drive, &id, None);
    let ready = env.ready("report.txt").await;
    assert_eq!(env.bytes(&ready), b"quarterly");
    assert_eq!(env.cached_bytes().await, 9);
}

#[tokio::test]
async fn cut_stream_is_retried() {
    let bytes: Vec<u8> = (0..5000_u32).map(|n| (n % 241) as u8).collect();
    let env = Env::new().await;
    let id = env.file("report.bin", &bytes);
    env.sync(1).await;

    // Cut once: the second try gets all of it.
    env.fake
        .download_fault(&env.drive, &id, Some(DownloadFault::CutOnce(100)));
    let ready = env.ready("report.bin").await;
    assert_eq!(env.bytes(&ready), bytes);
    assert_eq!(env.downloads(), 2);
    assert_eq!(env.item("report.bin").await.sha256, Some(sha(&bytes)));
    drop(ready);

    // Cut every time: three tries in all, and nothing is kept.
    let other: Vec<u8> = (0..6000_u32).map(|n| (n % 239) as u8).collect();
    let second = env.file("never.bin", &other);
    env.sync(2).await;
    env.fake
        .download_fault(&env.drive, &second, Some(DownloadFault::CutAfter(100)));
    let before = env.downloads();
    assert_eq!(env.refused("never.bin").await, ExternalError::Offline);
    assert_eq!(env.downloads() - before, 3);
    assert_eq!(env.item("never.bin").await.sha256, None);
    assert_eq!(env.cached_bytes().await, 5000);
}

#[tokio::test]
async fn gone_forbidden_locked_flagged_are_remembered() {
    let env = Env::new().await;
    let gone = env.file("gone.txt", b"gone");
    let denied = env.file("denied.txt", b"denied");
    let locked = env.file("locked.txt", b"locked");
    let flagged = env.file("flagged.txt", b"flagged");
    env.sync(1).await;

    // Not found: gone, remembered, and the library is looked at again.
    env.fake
        .fail_item(&env.drive, &gone, Some(ItemFault::NotFound));
    assert_eq!(env.refused("gone.txt").await, ExternalError::Gone);
    assert_eq!(
        env.item("gone.txt").await.unavailable,
        Some(Unavailable::Gone)
    );
    assert!(env.state.sources().take_wake_for_tests(env.library));
    let asked = env.item_requests();
    assert_eq!(env.refused("gone.txt").await, ExternalError::Gone);
    assert_eq!(
        env.item_requests(),
        asked,
        "a remembered refusal asks nothing"
    );

    // Forbidden: denied, remembered.
    env.fake
        .fail_item(&env.drive, &denied, Some(ItemFault::Forbidden));
    assert_eq!(env.refused("denied.txt").await, ExternalError::Denied);
    assert_eq!(
        env.item("denied.txt").await.unavailable,
        Some(Unavailable::Denied)
    );
    let asked = env.item_requests();
    assert_eq!(env.refused("denied.txt").await, ExternalError::Denied);
    assert_eq!(env.item_requests(), asked);

    // Locked: noted, and asked again at every read, which finds it open when it is.
    env.fake
        .fail_item(&env.drive, &locked, Some(ItemFault::Locked));
    assert_eq!(env.refused("locked.txt").await, ExternalError::Locked);
    assert_eq!(
        env.item("locked.txt").await.unavailable,
        Some(Unavailable::Locked)
    );
    let asked = env.item_requests();
    assert_eq!(env.refused("locked.txt").await, ExternalError::Locked);
    assert_eq!(env.item_requests(), asked + 1);
    env.fake.fail_item(&env.drive, &locked, None);
    let ready = env.ready("locked.txt").await;
    assert_eq!(env.bytes(&ready), b"locked");
    assert_eq!(env.item("locked.txt").await.unavailable, None);
    drop(ready);

    // Flagged as malware since the last listing: never downloaded.
    let downloads = env.downloads();
    env.fake.set_malware(&env.drive, &flagged, true);
    assert_eq!(env.refused("flagged.txt").await, ExternalError::Flagged);
    assert_eq!(
        env.item("flagged.txt").await.unavailable,
        Some(Unavailable::Flagged)
    );
    assert_eq!(env.downloads(), downloads);
    assert!(env.state.sources().take_wake_for_tests(env.library));
    // Still marked at the next read: still never downloaded.
    assert_eq!(env.refused("flagged.txt").await, ExternalError::Flagged);
    assert_eq!(env.downloads(), downloads);
}

#[tokio::test]
async fn a_flagged_or_restricted_row_is_refused_though_the_node_is_still_there() {
    let env = Env::with_connection(None, true).await;
    let secret = env
        .fake
        .add_folder(&env.drive, &env.root, "Secret")
        .unwrap();
    env.fake.set_own_permissions(&env.drive, &secret, true);
    env.fake
        .add_file(&env.drive, &secret, "private.txt", b"for a few people")
        .unwrap();
    env.file("open.txt", b"for everyone");
    env.file("risky.txt", b"risky");
    env.sync(0).await;
    // Shown while the administrator allows it, and cached.
    let ready = env.ready("Secret/private.txt").await;
    assert_eq!(env.bytes(&ready), b"for a few people");
    drop(ready);
    drop(env.ready("risky.txt").await);
    drop(env.ready("open.txt").await);
    let downloads = env.downloads();
    let asked = env.item_requests();

    // Turned off, with no listing since: the node is still there, its content still cached,
    // and nothing is served.
    assert!(
        env.db()
            .set_graph_show_restricted(env.library, false)
            .await
            .unwrap()
    );
    assert_eq!(
        env.refused("Secret/private.txt").await,
        ExternalError::Denied
    );
    // The file in the restricted folder is not marked unavailable: it is shown again as soon
    // as the administrator allows it.
    assert_eq!(env.item("Secret/private.txt").await.unavailable, None);
    assert_eq!(
        env.item_requests(),
        asked,
        "refused before asking SharePoint"
    );
    // What is not restricted is untouched.
    let open = env.ready("open.txt").await;
    assert_eq!(env.bytes(&open), b"for everyone");
    drop(open);

    // Marked as malware in the table (the last pull saw it), still cached and still listed.
    sqlx::query("update source_graph_items set flagged = true where library_id = $1 and name = $2")
        .bind(env.library.0)
        .bind("risky.txt")
        .execute(env.db().test_pool())
        .await
        .unwrap();
    let asked = env.item_requests();
    assert_eq!(env.refused("risky.txt").await, ExternalError::Flagged);
    assert_eq!(env.item_requests(), asked);
    assert_eq!(env.downloads(), downloads);
    assert_eq!(
        env.item("risky.txt").await.unavailable,
        Some(Unavailable::Flagged)
    );
}

#[tokio::test]
async fn held_by_scanner_answers_423() {
    let mut infected = b"report prefix ".to_vec();
    infected.extend_from_slice(&eicar());
    let clean = b"clean report".to_vec();
    let env = Env::new().await;
    env.file("infected.txt", &infected);
    env.file("clean.txt", &clean);
    env.sync(1).await;
    let scanner = FakeIcap::start("127.0.0.1:0".parse().unwrap(), Behaviour::default()).unwrap();
    env.db()
        .set_setting(env.admin.id, SCANNER_URL, json!(scanner.url()))
        .await
        .unwrap();

    let bad_node = env.node("infected.txt").await;
    let bad_state = env.state.clone();
    let bad = tokio::spawn(async move { materialise(&bad_state, bad_node).await });
    wait_scan_row(&env.db(), &infected).await;
    assert_eq!(
        server::scan_once(&env.state, OffsetDateTime::now_utc()).await,
        1
    );
    assert!(matches!(
        bad.await.unwrap(),
        Err(ExternalError::Held(ScanState::Infected))
    ));
    let (status, answer) = {
        let response = env
            .server
            .http(Some(&env.admin))
            .get(env.server.url(&format!("/api/docs/{}/content", bad_node.0)))
            .send()
            .await
            .unwrap();
        (response.status(), response.json::<Value>().await.unwrap())
    };
    assert_eq!(status, StatusCode::LOCKED, "{answer}");
    assert_eq!(answer["scan"], "infected");

    // Clean content waits for its scan, then opens.
    let clean_node = env.node("clean.txt").await;
    let clean_state = env.state.clone();
    let clean_read = tokio::spawn(async move { materialise(&clean_state, clean_node).await });
    wait_scan_row(&env.db(), &clean).await;
    assert_eq!(
        server::scan_once(&env.state, OffsetDateTime::now_utc()).await,
        1
    );
    let ready = clean_read.await.unwrap().unwrap().unwrap();
    assert_eq!(env.bytes(&ready), clean);
}

#[tokio::test]
async fn offline_serves_cached_copy() {
    let mut env = Env::new().await;
    env.file("cached.txt", b"opened before");
    env.file("fresh.txt", b"never opened");
    env.sync(1).await;
    drop(env.ready("cached.txt").await);

    env.fake.stop();

    let ready = env.ready("cached.txt").await;
    assert_eq!(env.bytes(&ready), b"opened before");
    drop(ready);
    assert_eq!(env.refused("fresh.txt").await, ExternalError::Offline);
    assert_eq!(env.item("fresh.txt").await.sha256, None);
    // Still served after it is known to be offline, with nothing sent.
    let ready = env.ready("cached.txt").await;
    assert_eq!(env.bytes(&ready), b"opened before");
}

#[tokio::test]
async fn no_quota_used() {
    let env = Env::new().await;
    env.file("quota.bin", &[b'q'; 50_000]);
    env.sync(1).await;
    let site = env.db().node(env.library).await.unwrap().unwrap().site;
    let before = env.db().site_usage(site).await.unwrap();

    let ready = env.ready("quota.bin").await;

    assert_eq!(ready.blob.size, 50_000);
    assert_eq!(env.db().site_usage(site).await.unwrap(), before);
    assert_eq!(env.cached_bytes().await, 50_000);
}

#[tokio::test]
async fn download_url_never_logged() {
    let env = Env::new().await;
    env.file("good.txt", b"good bytes");
    let bad = env.file("bad.txt", b"bad bytes");
    env.sync(1).await;
    env.fake
        .download_fault(&env.drive, &bad, Some(DownloadFault::WrongBytes));
    drop(env.ready("good.txt").await);
    assert_eq!(env.refused("bad.txt").await, ExternalError::Failed);

    // The addresses SharePoint gave: none is in anything recorded, in an answer of the server,
    // or sent a token.
    let addresses = env.download_paths();
    assert!(addresses.len() >= 2, "{addresses:?}");
    let bad_node = env.node("bad.txt").await;
    let response = env
        .server
        .http(Some(&env.admin))
        .get(env.server.url(&format!("/api/docs/{}/content", bad_node.0)))
        .send()
        .await
        .unwrap();
    let answered = format!("{:?} {}", response.status(), response.text().await.unwrap());
    let recorded = env.recorded_text().await;
    for address in &addresses {
        let opaque = address.trim_start_matches("/download/");
        assert!(!recorded.contains(opaque), "{recorded}");
        assert!(!answered.contains(opaque), "{answered}");
    }
    assert_eq!(env.fake.seen().download_token_faults, 0);

    // And the library, as seen by anyone who may see it, says nothing of them either.
    let (_, source) = call(
        &env.server,
        &env.admin,
        Method::GET,
        &format!("/api/libraries/{}/source", env.library.0),
        None,
    )
    .await;
    for address in &addresses {
        assert!(
            !source
                .to_string()
                .contains(address.trim_start_matches("/download/"))
        );
    }
}

#[tokio::test]
async fn changed_item_wakes_library() {
    let env = Env::new().await;
    let id = env.file("report.txt", b"quarterly");
    env.sync(1).await;
    let before = env.item("report.txt").await;
    drop(env.ready("report.txt").await);
    assert!(env.cached_bytes().await > 0);
    // Taken: what the first sync and read left.
    let _ = env.state.sources().take_wake_for_tests(env.library);

    // Replaced in SharePoint since the listing: the read goes on with the new file.
    env.fake.set_content(&env.drive, &id, b"quarterly, revised");
    let ready = env.ready("report.txt").await;

    assert_eq!(env.bytes(&ready), b"quarterly, revised");
    assert_eq!(ready.blob, BlobRef::of(b"quarterly, revised"));
    assert!(env.state.sources().take_wake_for_tests(env.library));
    let after = env.item("report.txt").await;
    assert_ne!(after.tag, before.tag);
    assert_eq!(after.size, 18);
    assert_eq!(
        after.tag,
        format!(
            "q18-{}",
            server::quickxor::hash_bytes(b"quarterly, revised")
        )
    );
    assert_ne!(after.revision, before.revision);
    assert_eq!(after.sha256, Some(sha(b"quarterly, revised")));
    assert_eq!(ready.revision, after.revision);
    // The listing that follows agrees and keeps what was read.
    env.sync(2).await;
    let listed = env.item("report.txt").await;
    assert_eq!(listed.tag, after.tag);
    assert_eq!(listed.sha256, after.sha256);
}

#[tokio::test]
async fn a_withdrawn_approval_refuses_even_cached_content() {
    let env = Env::new().await;
    env.file("report.txt", b"quarterly");
    env.sync(1).await;
    drop(env.ready("report.txt").await);
    let (status, answer) = call(
        &env.server,
        &env.admin,
        Method::DELETE,
        &format!("/api/settings/microsoft365/libraries/{}", env.approval),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    assert_eq!(env.refused("report.txt").await, ExternalError::NotApproved);
}

#[tokio::test]
async fn a_flagged_file_is_never_served_from_cache_even_offline() {
    let env = Env::new().await;
    let names = ["a.txt", "b.txt", "c.txt"];
    let ids: Vec<String> = names
        .iter()
        .map(|name| env.file(name, name.as_bytes()))
        .collect();
    env.sync(1).await;
    for name in names {
        drop(env.ready(name).await);
    }
    // SharePoint calls them malware; one read of each notes it, before any listing does.
    for (name, id) in names.iter().zip(&ids) {
        env.fake.set_malware(&env.drive, id, true);
        assert_eq!(env.refused(name).await, ExternalError::Flagged);
    }
    // One is cleared again: asking SharePoint again is how it recovers.
    env.fake.set_malware(&env.drive, &ids[2], false);
    let ready = env.ready("c.txt").await;
    assert_eq!(env.bytes(&ready), b"c.txt");
    drop(ready);

    // Throttled: the cached copy of a flagged file is still not served.
    env.fake.throttle(429, 3600, fake_graph::Spell::Next(1000));
    assert_eq!(env.refused("a.txt").await, ExternalError::Flagged);
    // And the library is now known to be offline: the same.
    assert_eq!(env.refused("b.txt").await, ExternalError::Flagged);
}

#[tokio::test]
async fn a_flagged_file_is_not_served_when_graph_is_unreachable() {
    let mut env = Env::new().await;
    let id = env.file("a.txt", b"a");
    env.sync(1).await;
    drop(env.ready("a.txt").await);
    env.fake.set_malware(&env.drive, &id, true);
    assert_eq!(env.refused("a.txt").await, ExternalError::Flagged);
    env.fake.stop();
    assert_eq!(env.refused("a.txt").await, ExternalError::Flagged);
}

#[tokio::test]
async fn an_expired_download_address_is_asked_for_again_once() {
    let env = Env::new().await;
    let id = env.file("report.txt", b"quarterly");
    env.sync(1).await;
    env.fake
        .download_fault(&env.drive, &id, Some(DownloadFault::StaleOnce));

    let ready = env.ready("report.txt").await;

    assert_eq!(env.bytes(&ready), b"quarterly");
    assert_eq!(env.item_requests(), 2);
    assert_eq!(env.downloads(), 1);
}

/// The first download address is refused and, as it is, the item changes: the fresh address is
/// asked for, the item is judged again, and nothing is downloaded or cached.
async fn retry_finds_it_changed(then: Then) -> (Env, ExternalError) {
    let env = Env::new().await;
    let id = env.file("report.txt", b"quarterly");
    env.sync(1).await;
    env.fake
        .download_fault(&env.drive, &id, Some(DownloadFault::StaleThen(then)));

    let refused = env.refused("report.txt").await;

    assert_eq!(env.item_requests(), 2, "the fresh address was asked for");
    assert_eq!(env.downloads(), 0);
    assert_eq!(env.cached_bytes().await, 0);
    (env, refused)
}

#[tokio::test]
async fn the_retry_refuses_an_item_that_gained_permissions_of_its_own() {
    let (env, refused) = retry_finds_it_changed(Then::Restricted).await;
    assert_eq!(refused, ExternalError::Denied);
    // Not noted on the item: it shows again when the administrator allows it.
    assert_eq!(env.item("report.txt").await.unavailable, None);
}

#[tokio::test]
async fn the_retry_refuses_an_item_that_became_flagged() {
    let (env, refused) = retry_finds_it_changed(Then::Flagged).await;
    assert_eq!(refused, ExternalError::Flagged);
    assert_eq!(
        env.item("report.txt").await.unavailable,
        Some(Unavailable::Flagged)
    );
}

#[tokio::test]
async fn the_retry_answers_gone_for_a_deleted_item() {
    let (env, refused) = retry_finds_it_changed(Then::Deleted).await;
    assert_eq!(refused, ExternalError::Gone);
    assert_eq!(
        env.item("report.txt").await.unavailable,
        Some(Unavailable::Gone)
    );
}

#[tokio::test]
async fn a_file_restricted_in_sharepoint_since_the_listing_is_refused() {
    let env = Env::new().await;
    let id = env.file("report.txt", b"quarterly");
    env.sync(1).await;
    env.fake.set_own_permissions(&env.drive, &id, true);

    assert_eq!(env.refused("report.txt").await, ExternalError::Denied);

    assert_eq!(env.downloads(), 0);
    assert_eq!(env.cached_bytes().await, 0);
}

#[tokio::test]
async fn a_locked_file_with_a_verified_copy_is_still_read() {
    let env = Env::new().await;
    let id = env.file("report.txt", b"quarterly");
    env.sync(1).await;
    drop(env.ready("report.txt").await);
    env.fake.fail_item(&env.drive, &id, Some(ItemFault::Locked));

    let ready = env.ready("report.txt").await;

    assert_eq!(env.bytes(&ready), b"quarterly");
    assert_eq!(env.downloads(), 1);
    assert_eq!(env.item("report.txt").await.unavailable, None);
}

#[tokio::test]
async fn a_flagged_note_blocks_a_locked_file_and_lifts_when_graph_says_clean() {
    let mut env = Env::new().await;
    let a = env.file("a.txt", b"a");
    let b = env.file("b.txt", b"b");
    env.sync(1).await;
    drop(env.ready("a.txt").await);
    drop(env.ready("b.txt").await);

    // Noted flagged, then SharePoint answers 423: the cached copy is still not served.
    env.fake.set_malware(&env.drive, &a, true);
    assert_eq!(env.refused("a.txt").await, ExternalError::Flagged);
    env.fake.set_malware(&env.drive, &a, false);
    env.fake.set_malware(&env.drive, &b, true);
    assert_eq!(env.refused("b.txt").await, ExternalError::Flagged);
    env.fake.fail_item(&env.drive, &b, Some(ItemFault::Locked));
    assert_eq!(env.refused("b.txt").await, ExternalError::Flagged);
    env.fake.fail_item(&env.drive, &b, None);

    // Cleared in SharePoint: an online read serves it and lifts the note, so it is then served
    // from the cache with SharePoint out of reach too.
    let ready = env.ready("a.txt").await;
    assert_eq!(env.bytes(&ready), b"a");
    drop(ready);
    assert_eq!(env.item("a.txt").await.unavailable, None);
    env.fake.stop();
    let ready = env.ready("a.txt").await;
    assert_eq!(env.bytes(&ready), b"a");
}
