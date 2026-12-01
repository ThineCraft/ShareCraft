//! SharePoint libraries kept in step through delta queries, end to end: the real SharePoint
//! source against the fake Graph and a real database. Every id and secret here is made up, and
//! no Microsoft service is called.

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

use collab_core::ids::NodeId;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Config, FakeGraph, Spell};
use records::{
    GRAPH_WITHDRAWN, LinkKind, NewGraphState, NewSource, Principal, SOURCE_MAX_FILES, SourceItem,
    SourceKind, SourceMode, SourceState, SourceStatus,
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::source_sync::{SyncError, SyncReport, sync_once};
use time::OffsetDateTime;
use uuid::Uuid;

/// The connection's poll time: a missing item waits this long before it goes to the bin.
const POLL: i64 = 120;

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    state: AppState,
    library: NodeId,
    tenant: Uuid,
    approval: Uuid,
    drive: String,
    root: String,
    start: OffsetDateTime,
}

impl Env {
    /// A server, the fake Graph with an empty library, a tenant and the library approved; not
    /// connected yet.
    async fn open() -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
        })
        .await;
        let admin = server.admin("Ada Admin").await;
        let state = server.app_state().await;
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
        Env {
            server,
            fake,
            admin,
            state,
            library,
            tenant,
            approval,
            drive,
            root,
            start: OffsetDateTime::now_utc(),
        }
    }

    /// Connects the library to the approved one: all of it, or the folder `folder_id`.
    async fn connect(&self, folder_id: Option<&str>, show_restricted: bool) {
        self.server
            .records_db()
            .connect_graph_source(
                &NewSource {
                    library: self.library,
                    kind: SourceKind::SharePoint,
                    owner: String::new(),
                    repo: String::new(),
                    branch: String::new(),
                    folder: String::new(),
                    location: None,
                    mode: SourceMode::ReadOnly,
                    token: None,
                    poll_seconds: u32::try_from(POLL).unwrap(),
                    connected_by: self.admin.id,
                },
                &NewGraphState {
                    approval: self.approval,
                    folder_id: folder_id.map(str::to_owned),
                    show_restricted,
                },
            )
            .await
            .unwrap();
    }

    async fn new() -> Env {
        let env = Env::open().await;
        env.connect(None, false).await;
        env
    }

    fn file(&self, parent: &str, name: &str, bytes: &[u8]) -> String {
        self.fake
            .add_file(&self.drive, parent, name, bytes)
            .unwrap()
    }

    fn folder(&self, parent: &str, name: &str) -> String {
        self.fake.add_folder(&self.drive, parent, name).unwrap()
    }

    /// Syncs as of `seconds` after the test started.
    async fn sync(&self, seconds: i64) -> Result<Option<SyncReport>, SyncError> {
        sync_once(
            &self.state,
            self.library,
            self.start + time::Duration::seconds(seconds),
        )
        .await
    }

    async fn synced(&self, seconds: i64) -> SyncReport {
        self.sync(seconds)
            .await
            .unwrap()
            .expect("the library changed")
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

    async fn items(&self) -> Vec<SourceItem> {
        self.server
            .records_db()
            .source_items(self.library)
            .await
            .unwrap()
    }

    async fn paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self.items().await.into_iter().map(|i| i.path).collect();
        paths.sort();
        paths
    }

    async fn item(&self, path: &str) -> SourceItem {
        self.items()
            .await
            .into_iter()
            .find(|item| item.path == path)
            .unwrap_or_else(|| panic!("no source item at {path}"))
    }

    async fn node(&self, id: NodeId) -> records::Node {
        self.server.records_db().node(id).await.unwrap().unwrap()
    }

    async fn in_bin(&self, node: NodeId) -> bool {
        self.server
            .records_db()
            .node(node)
            .await
            .unwrap()
            .is_some_and(|node| node.deleted)
    }

    async fn children(&self, parent: NodeId) -> Vec<String> {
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

    /// Delta requests the fake answered so far.
    fn delta_requests(&self) -> usize {
        self.fake
            .log()
            .iter()
            .filter(|entry| entry.method == "GET" && entry.path.ends_with("/delta"))
            .count()
    }

    /// Drops the tenant's client, so the wait SharePoint asked for is forgotten.
    fn forget_client(&self) {
        self.state.graphs().forget(self.tenant);
    }

    /// Every event, last error and hidden detail recorded, as text: none may carry a link.
    async fn recorded_text(&self) -> String {
        let events: Vec<Value> = sqlx::query_scalar("select detail from events order by id")
            .fetch_all(self.server.records_db().test_pool())
            .await
            .unwrap();
        let status = self.status().await;
        format!(
            "{events:?} {:?} {}",
            status.last_error, status.hidden_detail
        )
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

fn quick_tag(bytes: &[u8]) -> String {
    format!("q{}-{}", bytes.len(), server::quickxor::hash_bytes(bytes))
}

fn assert_no_links(text: &str) {
    assert!(!text.contains("http"), "a link was recorded: {text}");
    assert!(
        !text.contains("token="),
        "a delta link was recorded: {text}"
    );
    assert!(
        !text.contains("skiptoken"),
        "a next link was recorded: {text}"
    );
}

#[tokio::test]
async fn first_sync_creates_folders_and_files() {
    let env = Env::new().await;
    let reports = env.folder(&env.root, "Reports");
    let q1 = env.file(&reports, "q1.txt", b"first quarter");
    let empty = env.folder(&env.root, "Empty");
    let readme = env.file(&env.root, "readme.md", b"# Team");

    let report = env.synced(0).await;
    assert_eq!(report.added, 2, "files added");
    assert_eq!((report.changed, report.removed, report.moved), (0, 0, 0));
    assert_eq!(
        env.paths().await,
        ["Empty", "Reports", "Reports/q1.txt", "readme.md"]
    );
    let ids: Vec<(String, Option<String>)> = env
        .items()
        .await
        .into_iter()
        .map(|i| (i.path, i.remote_id))
        .collect();
    for (path, id) in [
        ("Reports", &reports),
        ("Reports/q1.txt", &q1),
        ("Empty", &empty),
        ("readme.md", &readme),
    ] {
        assert!(
            ids.contains(&(path.to_owned(), Some(id.clone()))),
            "{path} carries its driveItem id: {ids:?}"
        );
    }
    let file = env.item("Reports/q1.txt").await;
    assert_eq!(
        file.blob_sha.as_deref(),
        Some(quick_tag(b"first quarter").as_str())
    );
    let folder = env.item("Reports").await;
    assert_eq!(env.node(file.node).await.parent, Some(folder.node));
    assert_eq!(
        env.children(env.library).await,
        ["Empty", "Reports", "readme.md"]
    );
    let external = env
        .server
        .records_db()
        .external_item(file.node)
        .await
        .unwrap()
        .expect("a SharePoint file is external");
    assert_eq!(external.kind, SourceKind::SharePoint);
    assert_eq!(external.remote_id.as_deref(), Some(q1.as_str()));
    assert!(
        external.mtime_ns > 1_767_225_600_000_000_000,
        "the item's own time"
    );

    let status = env.status().await;
    assert_eq!(status.state, SourceState::Ok);
    assert_eq!(status.files, 2);
    assert_eq!(status.hidden, 0);
    let state = env
        .server
        .records_db()
        .graph_state(env.library)
        .await
        .unwrap()
        .unwrap();
    assert!(state.delta_link.is_some() && state.cursor.is_none());
    assert_no_links(&env.recorded_text().await);
}

#[tokio::test]
async fn interrupted_first_sync_resumes_from_cursor() {
    let env = Env::new().await;
    for n in 0..4 {
        env.file(
            &env.root,
            &format!("file-{n}.txt"),
            format!("file {n}").as_bytes(),
        );
    }
    // Five items (the top folder and four files) in pages of two: three pages.
    env.fake.set_page_size(2);
    // The client signs in before the sync, so the throttle counts only delta pages: the first
    // page is answered, the second is refused with a long wait.
    let graph = env
        .state
        .graphs()
        .for_tenant(&env.state, env.tenant)
        .await
        .unwrap();
    graph.drive(&env.drive).await.unwrap();
    env.fake
        .throttle(429, 120, Spell::After { pass: 1, then: 1 });

    let answer = env.sync(0).await;
    assert!(
        matches!(answer, Err(SyncError::RateLimited(_))),
        "{answer:?}"
    );
    assert!(env.items().await.is_empty(), "nothing reaches the tree");
    let state = env
        .server
        .records_db()
        .graph_state(env.library)
        .await
        .unwrap()
        .unwrap();
    assert!(state.cursor.is_some(), "where the walk stopped is kept");
    assert!(state.delta_link.is_none());

    env.forget_client();
    let before = env.delta_requests();
    let report = env.synced(1).await;
    assert_eq!(report.added, 4);
    assert_eq!(
        env.delta_requests() - before,
        2,
        "the walk went on from its second page"
    );
}

#[tokio::test]
async fn unchanged_library_costs_one_request() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    env.synced(0).await;
    let before = env.fake.log().len();

    assert!(env.sync(1).await.unwrap().is_none());
    let after = env.fake.log();
    assert_eq!(after.len() - before, 1, "{:?}", &after[before..]);
    assert!(after[before].path.ends_with("/delta"));
    assert_eq!(env.status().await.state, SourceState::Ok);
}

#[tokio::test]
async fn rename_in_sharepoint_keeps_node_and_link() {
    let env = Env::new().await;
    let id = env.file(&env.root, "draft.txt", b"the text");
    env.file(&env.root, "other.txt", b"other");
    env.synced(0).await;
    let node = env.item("draft.txt").await.node;
    let (link, _) = env
        .server
        .records_db()
        .create_link(env.admin.id, node, LinkKind::SignedIn, "viewer", None)
        .await
        .unwrap();

    env.fake.rename(&env.drive, &id, "final.txt");
    let report = env.synced(1).await;
    assert_eq!(report.moved, 1);
    assert_eq!((report.added, report.removed), (0, 0));
    assert_eq!(env.item("final.txt").await.node, node);
    assert_eq!(env.node(node).await.name, "final.txt");
    let link = env
        .server
        .records_db()
        .link(link.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(link.node, node);
    assert!(link.revoked.is_none());
}

#[tokio::test]
async fn folder_rename_keeps_children_nodes() {
    let env = Env::new().await;
    let docs = env.folder(&env.root, "docs");
    env.file(&docs, "a.txt", b"a");
    let sub = env.folder(&docs, "sub");
    env.file(&sub, "b.txt", b"b");
    env.synced(0).await;
    let (d, a, s, b) = (
        env.item("docs").await.node,
        env.item("docs/a.txt").await.node,
        env.item("docs/sub").await.node,
        env.item("docs/sub/b.txt").await.node,
    );

    // SharePoint reports the folder alone; what is in it is not reported again.
    env.fake.rename(&env.drive, &docs, "guide");
    env.synced(1).await;
    assert_eq!(
        env.paths().await,
        ["guide", "guide/a.txt", "guide/sub", "guide/sub/b.txt"]
    );
    assert_eq!(env.item("guide").await.node, d);
    assert_eq!(env.item("guide/a.txt").await.node, a);
    assert_eq!(env.item("guide/sub").await.node, s);
    assert_eq!(env.item("guide/sub/b.txt").await.node, b);
    assert_eq!(env.node(d).await.name, "guide");
    assert_eq!(env.node(b).await.parent, Some(s));
    assert_eq!(env.children(env.library).await, ["guide"]);
}

#[tokio::test]
async fn move_between_folders_keeps_permissions() {
    let env = Env::new().await;
    let drafts = env.folder(&env.root, "drafts");
    let done = env.folder(&env.root, "done");
    let report = env.file(&drafts, "report.txt", b"the report");
    env.file(&done, "old.txt", b"old");
    env.synced(0).await;
    let node = env.item("drafts/report.txt").await.node;
    let carol = env.server.user("Carol").await;
    env.server
        .records_db()
        .set_node_access(
            env.admin.id,
            node,
            Principal::User(carol.id),
            Some("viewer"),
        )
        .await
        .unwrap();

    env.fake.move_to(&env.drive, &report, &done);
    let synced = env.synced(1).await;
    assert_eq!(synced.moved, 1);
    assert_eq!((synced.added, synced.removed), (0, 0));
    assert_eq!(env.item("done/report.txt").await.node, node);
    assert_eq!(
        env.node(node).await.parent,
        Some(env.item("done").await.node)
    );
    assert!(
        env.server
            .records_db()
            .effective_access(carol.id, node)
            .await
            .unwrap()
            .is_some(),
        "the file's own permission moved with it"
    );
}

#[tokio::test]
async fn move_into_a_new_folder_keeps_the_node() {
    let env = Env::new().await;
    let id = env.file(&env.root, "notes.txt", b"notes");
    env.file(&env.root, "stays.txt", b"stays");
    env.synced(0).await;
    let node = env.item("notes.txt").await.node;

    let archive = env.folder(&env.root, "Archive");
    env.fake.move_to(&env.drive, &id, &archive);
    let report = env.synced(1).await;
    assert_eq!(report.moved, 1);
    assert_eq!(report.removed, 0);
    assert_eq!(env.item("Archive/notes.txt").await.node, node);
    let folder = env.item("Archive").await;
    assert_eq!(folder.remote_id.as_deref(), Some(archive.as_str()));
    assert_eq!(env.node(node).await.parent, Some(folder.node));
}

#[tokio::test]
async fn delete_waits_one_grace_then_bins() {
    let env = Env::new().await;
    let gone = env.file(&env.root, "gone.txt", b"gone");
    env.file(&env.root, "stays.txt", b"stays");
    env.synced(0).await;
    let node = env.item("gone.txt").await.node;

    env.fake.delete(&env.drive, &gone);
    env.sync(1).await.unwrap();
    assert!(!env.in_bin(node).await, "one poll of grace");
    // Nothing new in SharePoint, but the library still holds what the table no longer does.
    env.sync(1 + POLL).await.unwrap();
    assert!(env.in_bin(node).await);
    assert_eq!(env.paths().await, ["stays.txt"]);
    // Now the library holds what the table says: one request, nothing to do.
    assert!(env.sync(2 + POLL).await.unwrap().is_none());
}

#[tokio::test]
async fn resync_removes_only_unseen() {
    let env = Env::new().await;
    env.file(&env.root, "kept.txt", b"kept");
    let lost = env.file(&env.root, "lost.txt", b"lost");
    env.synced(0).await;
    let kept = env.item("kept.txt").await.node;
    let lost_node = env.item("lost.txt").await.node;

    // The bookmark is no longer good; the walk from the start does not see the lost file.
    env.fake.delete(&env.drive, &lost);
    env.fake.force_resync(&env.drive);
    env.sync(1).await.unwrap();
    assert_eq!(env.item("kept.txt").await.node, kept);
    assert!(!env.in_bin(kept).await);
    assert!(!env.in_bin(lost_node).await, "one poll of grace");
    env.sync(1 + POLL).await.unwrap();
    assert!(env.in_bin(lost_node).await);
    assert_eq!(env.paths().await, ["kept.txt"]);
    let state = env
        .server
        .records_db()
        .graph_state(env.library)
        .await
        .unwrap()
        .unwrap();
    assert!(!state.resyncing);
}

#[tokio::test]
async fn empty_answer_removes_nothing() {
    let env = Env::new().await;
    let a = env.file(&env.root, "a.txt", b"a");
    let b = env.file(&env.root, "b.txt", b"b");
    env.synced(0).await;
    let before = env.items().await;

    env.fake.delete(&env.drive, &a);
    env.fake.delete(&env.drive, &b);
    let answer = env.sync(1).await;
    assert_eq!(
        answer,
        Err(SyncError::Failed(
            "SharePoint returned nothing; nothing was removed.".to_owned()
        ))
    );
    let answer = env.sync(1 + POLL).await;
    assert!(matches!(answer, Err(SyncError::Failed(_))), "{answer:?}");
    assert_eq!(env.items().await, before);
    for item in before {
        assert!(!env.in_bin(item.node).await);
    }
}

#[tokio::test]
async fn a_repeated_item_in_one_delta_round_is_one_entry() {
    let env = Env::new().await;
    let folder = env.folder(&env.root, "docs");
    env.file(&folder, "a.txt", b"a");
    env.file(&env.root, "b.txt", b"b");
    env.fake.set_repeat_items(true);

    let report = env.synced(0).await;
    assert_eq!(report.added, 2);
    let items = env.items().await;
    assert_eq!(items.len(), 3);
    assert!(
        items.iter().all(|item| item.remote_id.is_some()),
        "no identity is ambiguous: {items:?}"
    );
    // A later round that repeats an item changes nothing.
    env.file(&env.root, "c.txt", b"c");
    let report = env.synced(1).await;
    assert_eq!((report.added, report.removed, report.moved), (1, 0, 0));
    assert!(
        env.items()
            .await
            .iter()
            .all(|item| item.remote_id.is_some())
    );
}

#[tokio::test]
async fn onenote_and_flagged_are_hidden_and_counted() {
    let env = Env::new().await;
    env.fake
        .add_package(&env.drive, &env.root, "Team notebook")
        .unwrap();
    let flagged = env.file(&env.root, "flagged.pdf", b"not really a pdf");
    env.fake.set_malware(&env.drive, &flagged, true);
    env.file(&env.root, "~$draft.docx", b"lock");
    env.file(&env.root, "fine.txt", b"fine");

    env.synced(0).await;
    assert_eq!(env.paths().await, ["fine.txt"]);
    let status = env.status().await;
    assert_eq!(status.hidden, 3);
    assert_eq!(status.hidden_detail["packages"], 1);
    assert_eq!(status.hidden_detail["flagged"], 1);
    assert_eq!(status.hidden_detail["system"], 1);
    assert_eq!(status.hidden_detail["restricted"], 0);
}

#[tokio::test]
async fn restricted_folder_hidden_by_default_and_shown_when_allowed() {
    let env = Env::new().await;
    let restricted = env.folder(&env.root, "Restricted");
    env.fake.set_own_permissions(&env.drive, &restricted, true);
    env.file(&restricted, "private.txt", b"for a few people");
    env.file(&env.root, "public.txt", b"for everyone");

    env.synced(0).await;
    assert_eq!(env.paths().await, ["public.txt"]);
    let status = env.status().await;
    assert_eq!(status.hidden, 1);
    assert_eq!(status.hidden_detail["restricted"], 1);

    // The administrator allows them for this library; the change makes it due again.
    sqlx::query("update source_graph set show_restricted = true where library_id = $1")
        .bind(env.library.0)
        .execute(env.server.records_db().test_pool())
        .await
        .unwrap();
    env.server
        .records_db()
        .requeue_source(env.library, None)
        .await
        .unwrap();
    env.synced(1).await;
    assert_eq!(
        env.paths().await,
        ["Restricted", "Restricted/private.txt", "public.txt"]
    );
    assert_eq!(env.status().await.hidden, 0);
}

#[tokio::test]
async fn subfolder_connection_shows_only_its_subtree() {
    let env = Env::open().await;
    let team = env.folder(&env.root, "Team");
    let plans = env.folder(&team, "Plans");
    env.file(&plans, "2027.txt", b"next year");
    env.file(&team, "notes.txt", b"notes");
    env.file(&env.root, "outside.txt", b"not shown");
    env.connect(Some(&team), false).await;

    env.synced(0).await;
    assert_eq!(env.paths().await, ["Plans", "Plans/2027.txt", "notes.txt"]);
    assert_eq!(env.status().await.hidden, 0);
    assert_eq!(env.children(env.library).await, ["Plans", "notes.txt"]);
}

#[tokio::test]
async fn a_restricted_connected_folder_stays_hidden() {
    let env = Env::open().await;
    let secret = env.folder(&env.root, "Secret");
    env.fake.set_own_permissions(&env.drive, &secret, true);
    env.folder(&secret, "Plans");
    env.file(&secret, "a.txt", b"a");
    env.connect(Some(&secret), false).await;

    env.sync(0).await.unwrap();
    assert!(env.items().await.is_empty());
    assert!(env.children(env.library).await.is_empty());
    let status = env.status().await;
    assert_eq!(status.state, SourceState::Ok);
    assert_eq!(status.hidden, 1);
    assert_eq!(status.hidden_detail["restricted"], 1);
}

#[tokio::test]
async fn a_folder_inside_a_restricted_folder_stays_hidden() {
    let env = Env::open().await;
    let secret = env.folder(&env.root, "Secret");
    env.fake.set_own_permissions(&env.drive, &secret, true);
    let plans = env.folder(&secret, "Plans");
    env.file(&plans, "2027.txt", b"next year");
    env.file(&plans, "2028.txt", b"the year after");
    env.connect(Some(&plans), false).await;

    env.sync(0).await.unwrap();
    assert!(env.items().await.is_empty());
    assert_eq!(env.status().await.hidden_detail["restricted"], 2);
}

#[tokio::test]
async fn a_folder_above_restricted_after_connecting_hides_at_the_next_sync() {
    let env = Env::open().await;
    let secret = env.folder(&env.root, "Secret");
    let plans = env.folder(&secret, "Plans");
    env.file(&plans, "2027.txt", b"next year");
    env.connect(Some(&plans), false).await;
    env.synced(0).await;
    let node = env.item("2027.txt").await.node;

    env.fake.set_own_permissions(&env.drive, &secret, true);
    env.sync(1).await.unwrap();
    assert_eq!(env.status().await.hidden_detail["restricted"], 1);
    assert!(env.in_bin(node).await, "restricted: no grace");
    assert!(env.items().await.is_empty());
}

#[tokio::test]
async fn a_folder_restricted_after_the_first_sync_is_hidden_at_the_next() {
    let env = Env::new().await;
    let payroll = env.folder(&env.root, "Payroll");
    env.file(&payroll, "march.txt", b"march");
    env.file(&env.root, "public.txt", b"public");
    env.synced(0).await;
    assert_eq!(
        env.paths().await,
        ["Payroll", "Payroll/march.txt", "public.txt"]
    );
    let march = env.item("Payroll/march.txt").await.node;
    // The first listing marks every item as changed in permissions, and is trusted as it is:
    // nothing is read again one item at a time.
    assert!(
        !env.fake
            .log()
            .iter()
            .any(|entry| entry.method == "GET" && entry.path.ends_with("/permissions")),
        "the first listing read no item again"
    );

    // Only its permissions change: the folder's and the file's content tags stay as they were,
    // so the change list names the folder only because the request asked for sharing changes.
    env.fake.set_own_permissions(&env.drive, &payroll, true);
    env.synced(1).await;
    assert_eq!(env.paths().await, ["public.txt"]);
    assert!(env.in_bin(march).await, "restricted: no grace");
    assert_eq!(env.status().await.hidden_detail["restricted"], 1);
    // The sync read the folder's permissions again.
    let again = format!("/items/{payroll}/permissions");
    assert!(
        env.fake
            .log()
            .iter()
            .any(|entry| entry.method == "GET" && entry.path.ends_with(&again)),
        "the folder's permissions were read again"
    );

    // And back: the restriction lifted shows it again.
    env.fake.set_own_permissions(&env.drive, &payroll, false);
    env.synced(2).await;
    assert_eq!(
        env.paths().await,
        ["Payroll", "Payroll/march.txt", "public.txt"]
    );
}

#[tokio::test]
async fn restricted_and_flagged_items_leave_the_listing_at_once() {
    let env = Env::new().await;
    let team = env.folder(&env.root, "Team");
    let inner = env.folder(&team, "Inner");
    env.file(&inner, "plans.txt", b"plans");
    env.file(&team, "budget.txt", b"budget");
    let scan = env.file(&env.root, "scan.pdf", b"scan");
    let gone = env.file(&env.root, "gone.txt", b"gone");
    env.file(&env.root, "stays.txt", b"stays");
    env.synced(0).await;
    let plans = env.item("Team/Inner/plans.txt").await.node;
    let budget = env.item("Team/budget.txt").await.node;
    let scan_node = env.item("scan.pdf").await.node;
    let gone_node = env.item("gone.txt").await.node;

    env.fake.set_own_permissions(&env.drive, &team, true);
    env.fake.set_malware(&env.drive, &scan, true);
    env.fake.delete(&env.drive, &gone);
    env.sync(1).await.unwrap();
    // Gone for a known cause: not in the listing on the very next sync.
    for node in [plans, budget, scan_node] {
        assert!(env.in_bin(node).await);
    }
    assert_eq!(env.paths().await, ["gone.txt", "stays.txt"]);
    assert_eq!(env.children(env.library).await, ["gone.txt", "stays.txt"]);
    // Any other disappearance keeps its grace poll.
    assert!(!env.in_bin(gone_node).await);
    env.sync(1 + POLL).await.unwrap();
    assert!(env.in_bin(gone_node).await);
}

#[tokio::test]
async fn only_empty_restricted_folders_left_is_a_true_empty_answer() {
    let env = Env::new().await;
    let a = env.file(&env.root, "a.txt", b"a");
    let private = env.folder(&env.root, "Private");
    env.synced(0).await;
    let node = env.item("a.txt").await.node;

    env.fake.delete(&env.drive, &a);
    env.fake.set_own_permissions(&env.drive, &private, true);
    env.sync(1).await.unwrap();
    assert_eq!(env.status().await.state, SourceState::Ok);
    env.sync(1 + POLL).await.unwrap();
    assert!(env.in_bin(node).await);
    assert!(env.items().await.is_empty());
}

#[tokio::test]
async fn moves_into_and_out_of_a_connected_folder() {
    let env = Env::open().await;
    let team = env.folder(&env.root, "Team");
    let inside = env.file(&team, "inside.txt", b"inside");
    env.file(&team, "stays.txt", b"stays");
    let outside = env.file(&env.root, "outside.txt", b"outside");
    env.connect(Some(&team), false).await;
    env.synced(0).await;
    let leaving = env.item("inside.txt").await.node;

    env.fake.move_to(&env.drive, &outside, &team);
    env.fake.move_to(&env.drive, &inside, &env.root);
    let report = env.synced(1).await;
    assert_eq!(report.added, 1);
    let arrived = env.item("outside.txt").await;
    assert_eq!(arrived.remote_id.as_deref(), Some(outside.as_str()));
    assert!(!env.in_bin(leaving).await, "one poll of grace");
    env.sync(1 + POLL).await.unwrap();
    assert!(env.in_bin(leaving).await);
    assert_eq!(env.paths().await, ["outside.txt", "stays.txt"]);
}

#[tokio::test]
async fn over_file_limit_is_refused_before_anything_is_created() {
    let env = Env::new().await;
    env.server
        .records_db()
        .set_setting(env.admin.id, SOURCE_MAX_FILES, json!(1))
        .await
        .unwrap();
    let docs = env.folder(&env.root, "docs");
    env.file(&docs, "a.txt", b"a");
    env.file(&env.root, "b.txt", b"b");

    let answer = env.sync(0).await;
    assert_eq!(
        answer,
        Err(SyncError::Failed(
            "The library holds more than 1 files, the most this server shows for one library, \
             so nothing was changed."
                .to_owned()
        ))
    );
    assert!(env.items().await.is_empty());
    assert!(env.children(env.library).await.is_empty());
    assert_eq!(env.status().await.state, SourceState::Failed);
}

#[tokio::test]
async fn revoked_grant_is_not_connected() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    env.synced(0).await;
    let before = env.items().await;

    env.fake.revoke("team");
    let answer = env.sync(1).await;
    assert_eq!(
        answer,
        Err(SyncError::NotConnected(
            "ShareCraft is no longer allowed to read this SharePoint site.".to_owned()
        ))
    );
    assert_eq!(env.status().await.state, SourceState::NotConnected);
    assert_eq!(env.items().await, before);
    assert_no_links(&env.recorded_text().await);
}

#[tokio::test]
async fn a_refused_sign_in_says_so_and_the_library_stays() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    env.synced(0).await;
    let before = env.items().await;

    // The application's secret ran out or was replaced: Microsoft refuses the one held here.
    env.fake.set_secret("a-new-secret-ShareCraft-does-not-hold");
    env.fake.expire_tokens();
    env.forget_client();
    let answer = env.sync(1).await;
    assert_eq!(
        answer,
        Err(SyncError::NotConnected(
            "ShareCraft could not sign in to Microsoft 365. An administrator can check the app's \
             secret."
                .to_owned()
        ))
    );
    assert_eq!(env.status().await.state, SourceState::NotConnected);
    assert_eq!(env.items().await, before);
    let recorded = env.recorded_text().await;
    assert_no_links(&recorded);
    assert!(!recorded.contains("a-new-secret"), "{recorded}");
}

#[tokio::test]
async fn a_deleted_connected_folder_says_so_and_the_library_stays() {
    let env = Env::open().await;
    let team = env.folder(&env.root, "Team");
    env.file(&team, "notes.txt", b"notes");
    env.connect(Some(&team), false).await;
    env.synced(0).await;
    let before = env.items().await;

    env.fake.delete(&env.drive, &team);
    let answer = env.sync(1).await;
    assert_eq!(
        answer,
        Err(SyncError::NotConnected(
            "The SharePoint folder this library shows is gone. A library owner can connect it \
             again."
                .to_owned()
        ))
    );
    assert_eq!(env.status().await.state, SourceState::NotConnected);
    assert_eq!(env.items().await, before);
}

#[tokio::test]
async fn withdrawn_approval_stops_cleanly() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    env.synced(0).await;
    let before = env.items().await;

    env.server
        .records_db()
        .withdraw_graph_library(env.approval)
        .await
        .unwrap();
    let answer = env.sync(1).await;
    assert_eq!(
        answer,
        Err(SyncError::NotConnected(GRAPH_WITHDRAWN.to_owned()))
    );
    assert_eq!(env.status().await.state, SourceState::NotConnected);
    assert_eq!(env.items().await, before);
}

#[tokio::test]
async fn throttled_sync_waits_retry_after() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    env.synced(0).await;
    let before = env.items().await;

    env.fake.throttle(429, 120, Spell::Next(1));
    let asked = OffsetDateTime::now_utc();
    let answer = env.sync(1).await;
    let Err(SyncError::RateLimited(until)) = answer else {
        panic!("not rate limited: {answer:?}");
    };
    assert!(until >= asked + time::Duration::seconds(119), "{until}");
    assert!(until <= OffsetDateTime::now_utc() + time::Duration::seconds(121));
    let status = env.status().await;
    assert_eq!(
        status.state,
        SourceState::RateLimited,
        "retrying, not failed"
    );
    // Stored to the microsecond.
    let retry_at = status.retry_at.unwrap();
    assert!(
        (retry_at - until).abs() < time::Duration::milliseconds(1),
        "{retry_at}"
    );
    let reason = status.last_error.unwrap();
    assert!(reason.starts_with("SharePoint asked"), "{reason}");
    assert_eq!(env.items().await, before);
    assert_no_links(&env.recorded_text().await);

    // Once the wait is over the library is read again.
    env.forget_client();
    env.file(&env.root, "b.txt", b"b");
    let report = env.synced(2).await;
    assert_eq!(report.added, 1);
}
