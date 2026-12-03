//! The write queue shared by every store that takes changes later (SharePoint, file shares,
//! GitHub; plans/2026-12-02-writeback-shared.html): the neutral records of migration 0037, the
//! away state with the store's own retry time, the generic queue core, and holding, the disk
//! check and the status answer for every queued kind. Against the fake Graph, the fake share and
//! the fake GitHub only; every id and secret here is made up.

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

use std::sync::Arc;
use std::time::Duration;

use collab_core::ids::{DocId, NodeId};
use common::fake_share::FakeShare;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Config, FakeGraph};
use records::{
    AwayReason, BlobRef, Editor, NewGraphState, NewOp, NewPendingWrite, NewSource, OpKind, Queued,
    S3Place, SHARE_ROOTS, SourceKind, SourceMode, Tri, Versioning, s3_location,
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::source_sync::sync_once;
use server::write_queue::{QueueKind, send_due};
use time::OffsetDateTime;
use uuid::Uuid;

#[cfg(windows)]
const SHARE_ROOT: &str = r"C:\write-queue-shared";
#[cfg(not(windows))]
const SHARE_ROOT: &str = "/write-queue-shared";

struct Env {
    server: TestServer,
    graph: FakeGraph,
    share: FakeShare,
    admin: TestUser,
    state: AppState,
    drive: String,
    root: String,
    start: OffsetDateTime,
}

impl Env {
    async fn new() -> Env {
        let graph = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&graph.graph_base(), &graph.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
        })
        .await;
        let admin = server.admin("Ada Admin").await;
        let state = server.app_state().await;
        state
            .graphs()
            .set_retries_for_tests(1, Duration::from_millis(1));
        let share = FakeShare::new(SHARE_ROOT);
        state.shares().set_fs(Arc::new(share.clone()));
        server
            .records_db()
            .set_setting(admin.id, SHARE_ROOTS, json!([SHARE_ROOT]))
            .await
            .unwrap();
        let drive = graph.add_drive("team", "Documents").unwrap();
        let root = graph.root_id(&drive).unwrap();
        Env {
            server,
            graph,
            share,
            admin,
            state,
            drive,
            root,
            start: OffsetDateTime::now_utc(),
        }
    }

    fn db(&self) -> records::Db {
        self.server.records_db()
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = self
            .server
            .http(Some(&self.admin))
            .request(method, self.server.url(path));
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

    fn source(&self, library: NodeId, kind: SourceKind) -> NewSource {
        NewSource {
            library,
            kind,
            owner: if kind == SourceKind::Github {
                "octo-org".into()
            } else {
                String::new()
            },
            repo: if kind == SourceKind::Github {
                "docs".into()
            } else {
                String::new()
            },
            branch: if kind == SourceKind::Github {
                "main".into()
            } else {
                String::new()
            },
            folder: String::new(),
            location: (kind == SourceKind::Share).then(|| SHARE_ROOT.to_owned()),
            mode: SourceMode::ReadOnly,
            token: None,
            poll_seconds: 300,
            connected_by: self.admin.id,
        }
    }

    /// A new, empty document library in the harness's site.
    async fn new_library(&self) -> NodeId {
        let first = common::Site::library(&self.server).await;
        let site = self.db().node(first).await.unwrap().unwrap().site;
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/api/sites/{}/libraries", site.0),
                Some(json!({
                    "name": format!("Library {}", Uuid::new_v4().simple()),
                    "kind": "document",
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        NodeId(body["id"].as_str().unwrap().parse().unwrap())
    }

    /// A new library connected read-only to the fake share's root.
    async fn share_library(&self) -> NodeId {
        let library = self.new_library().await;
        self.db()
            .connect_source(&self.source(library, SourceKind::Share))
            .await
            .unwrap();
        library
    }

    /// A new library connected read-only to a GitHub branch (never synced here).
    async fn github_library(&self) -> NodeId {
        let library = self.new_library().await;
        self.db()
            .connect_source(&self.source(library, SourceKind::Github))
            .await
            .unwrap();
        library
    }

    /// A new library connected read-only to a bucket (never listed here).
    async fn s3_library(&self) -> NodeId {
        let library = self.new_library().await;
        sqlx::query(
            "insert into settings (key, value, changed_at) values ($1, $2, now()) \
             on conflict (key) do update set value = excluded.value",
        )
        .bind(records::S3_ENDPOINTS)
        .bind(json!([{
            "name": "shared-endpoint",
            "url": "http://127.0.0.1:9",
            "region": "us-east-1",
            "path_style": true,
            "allow": ["127.0.0.0/8"],
        }]))
        .execute(self.db().test_pool())
        .await
        .unwrap();
        let mut source = self.source(library, SourceKind::S3);
        source.location = Some(s3_location("shared-endpoint", "shared-bucket", ""));
        source.token = Some(
            self.state
                .secret_store()
                .put(
                    &self.db(),
                    b"made-up-secret",
                    &server::source_sync::token_context(library),
                )
                .await
                .unwrap(),
        );
        self.db()
            .connect_s3_source(
                &source,
                &S3Place {
                    endpoint: "shared-endpoint".into(),
                    bucket: "shared-bucket".into(),
                    prefix: String::new(),
                    access_key_id: "AKIDSHAREDEXAMPLE".into(),
                    versioning: Versioning::Unknown,
                    conditional: Tri::Unknown,
                },
            )
            .await
            .unwrap();
        library
    }

    /// A new library connected read-only to the fake Graph's drive, through an approved tenant
    /// and library.
    async fn sharepoint_library(&self) -> NodeId {
        let library = self.new_library().await;
        let tenant = Uuid::new_v4();
        let config = self.graph.config();
        let (status, answer) = self
            .call(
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
        let (status, answer) = self
            .call(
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
        self.db()
            .connect_graph_source(
                &self.source(library, SourceKind::SharePoint),
                &NewGraphState {
                    approval,
                    folder_id: None,
                    show_restricted: false,
                },
            )
            .await
            .unwrap();
        library
    }

    async fn read_write(&self, library: NodeId) {
        assert!(
            self.db()
                .set_source_mode(library, SourceMode::ReadWrite)
                .await
                .unwrap()
        );
    }

    async fn sync(&self, library: NodeId, seconds: i64) {
        sync_once(
            &self.state,
            library,
            self.start + time::Duration::seconds(seconds),
        )
        .await
        .unwrap();
    }

    async fn node(&self, library: NodeId, path: &str) -> NodeId {
        self.db()
            .source_items(library)
            .await
            .unwrap()
            .into_iter()
            .find(|item| item.path == path)
            .unwrap_or_else(|| panic!("no source item at {path}"))
            .node
    }

    async fn scalar(&self, sql: &str, bind: Uuid) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .bind(bind)
            .fetch_one(self.db().test_pool())
            .await
            .unwrap()
    }
}

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

// --- Task 1: the records ---

#[tokio::test]
async fn away_reasons_full_gone_protected_round_trip() {
    let env = Env::new().await;
    let library = env.share_library().await;
    env.read_write(library).await;
    for reason in [AwayReason::Full, AwayReason::Gone, AwayReason::Protected] {
        assert_eq!(AwayReason::parse(reason.as_str()), Some(reason));
        env.db().set_away(library, reason, now()).await.unwrap();
        let away = env.db().away(library).await.unwrap().unwrap();
        assert_eq!(away.reason, reason);
        assert!(env.db().clear_away(library).await.unwrap());
    }
    assert_eq!(AwayReason::Full.as_str(), "full");
    assert_eq!(AwayReason::Gone.as_str(), "gone");
    assert_eq!(AwayReason::Protected.as_str(), "protected");
}

#[tokio::test]
async fn away_until_is_kept_and_cleared() {
    let env = Env::new().await;
    let library = env.share_library().await;
    env.read_write(library).await;
    let at = now();
    let until = at + time::Duration::hours(1);
    assert!(
        env.db()
            .set_away_until(library, AwayReason::Throttled, at, Some(until))
            .await
            .unwrap()
    );
    let away = env.db().away(library).await.unwrap().unwrap();
    // PostgreSQL keeps microseconds.
    let kept = away.until.unwrap();
    assert!(
        (kept - until).abs() < time::Duration::milliseconds(1),
        "{kept}"
    );
    // Without a time, set_away clears it.
    env.db()
        .set_away(library, AwayReason::Unreachable, at)
        .await
        .unwrap();
    assert_eq!(env.db().away(library).await.unwrap().unwrap().until, None);
    env.db()
        .set_away_until(library, AwayReason::Throttled, at, Some(until))
        .await
        .unwrap();
    assert!(env.db().clear_away(library).await.unwrap());
    assert_eq!(env.db().away(library).await.unwrap(), None);
    let left: Option<OffsetDateTime> =
        sqlx::query_scalar("select away_until from library_sources where library_id = $1")
            .bind(library.0)
            .fetch_one(env.db().test_pool())
            .await
            .unwrap();
    assert_eq!(left, None);
}

#[tokio::test]
async fn queued_entries_survive_the_rename_in_order() {
    let env = Env::new().await;
    let library = env.sharepoint_library().await;
    let folder = env.graph.add_folder(&env.drive, &env.root, "f").unwrap();
    env.graph
        .add_file(&env.drive, &folder, "a.txt", b"alpha")
        .unwrap();
    env.sync(library, 1).await;
    env.read_write(library).await;
    let folder = env.node(library, "f").await;
    let file = env.node(library, "f/a.txt").await;

    let at = now();
    let op = env
        .db()
        .queue_op(&NewOp {
            library,
            node: folder,
            kind: OpKind::Folder,
            name: Some("f"),
            parent: Some(library),
            old_name: None,
            old_parent: None,
            base_tag: None,
            by: env.admin.id,
            now: at,
        })
        .await
        .unwrap();
    let blob = BlobRef::of(b"changed");
    env.db().pin_cached(&blob, at).await.unwrap();
    env.db()
        .stage_write(&NewPendingWrite {
            node: file,
            library,
            path: "f/a.txt",
            blob,
            base_tag: None,
            seen_revision: None,
            by: env.admin.id,
            flush: false,
            room: false,
            now: at,
        })
        .await
        .unwrap();

    let queue = env.db().write_queue(library).await.unwrap();
    assert_eq!(queue.len(), 2, "{queue:?}");
    assert_eq!(queue[0].seq, op);
    assert!(matches!(
        queue[0].what,
        Queued::Op {
            kind: OpKind::Folder,
            ..
        }
    ));
    assert!(matches!(queue[1].what, Queued::Content(_)));
    assert!(queue[0].seq < queue[1].seq);
    // The old name answers the same.
    assert_eq!(env.db().sharepoint_queue(library).await.unwrap(), queue);
    assert_eq!(
        env.scalar(
            "select count(*) from source_ops where library_id = $1",
            library.0
        )
        .await,
        1
    );
}

#[tokio::test]
async fn source_kept_names_a_read_write_share_librarys_bytes() {
    let env = Env::new().await;
    let library = env.share_library().await;
    env.share.put("held.txt", b"held bytes");
    env.sync(library, 1).await;
    let node = env.node(library, "held.txt").await;
    let ready = server::external::materialise(&env.state, node)
        .await
        .unwrap()
        .unwrap();
    let sha = ready.blob.hex();
    let kept = |sha: String| {
        let db = env.db();
        async move {
            let n: i64 = sqlx::query_scalar("select count(*) from source_kept where sha256 = $1")
                .bind(sha)
                .fetch_one(db.test_pool())
                .await
                .unwrap();
            n
        }
    };
    assert_eq!(
        kept(sha.clone()).await,
        0,
        "a read-only share keeps nothing"
    );
    env.read_write(library).await;
    assert_eq!(kept(sha).await, 1);
}

#[tokio::test]
async fn a_github_library_may_be_read_write_in_the_records() {
    let env = Env::new().await;
    let library = env.github_library().await;
    assert_eq!(
        env.db()
            .set_source_mode(library, SourceMode::ReadWrite)
            .await,
        Ok(true)
    );
}

#[tokio::test]
async fn queued_and_held_libraries_by_kind() {
    let env = Env::new().await;
    let sharepoint = env.sharepoint_library().await;
    let share = env.share_library().await;
    let github = env.github_library().await;
    let bucket = env.s3_library().await;
    for library in [sharepoint, share, github, bucket] {
        env.read_write(library).await;
    }
    let mut queued = env.db().read_write_queued_libraries().await.unwrap();
    queued.sort_by_key(|(library, _)| library.0);
    let mut expected = vec![
        (sharepoint, SourceKind::SharePoint),
        (share, SourceKind::Share),
        (github, SourceKind::Github),
    ];
    expected.sort_by_key(|(library, _)| library.0);
    assert_eq!(queued, expected);
    let mut held = env.db().read_write_held_libraries().await.unwrap();
    held.sort_by_key(|library| library.0);
    let mut expected = vec![sharepoint, share];
    expected.sort_by_key(|library| library.0);
    assert_eq!(held, expected);
}

// --- Task 2: the generic queue core ---

/// A ready structure change queued for `node` of `library`.
async fn queue_folder(env: &Env, library: NodeId, node: NodeId) -> i64 {
    env.db()
        .queue_op(&NewOp {
            library,
            node,
            kind: OpKind::Folder,
            name: Some("f"),
            parent: Some(library),
            old_name: None,
            old_parent: None,
            base_tag: None,
            by: env.admin.id,
            now: now(),
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn away_until_holds_back_the_probe() {
    let env = Env::new().await;
    let library = env.sharepoint_library().await;
    env.graph.add_folder(&env.drive, &env.root, "f").unwrap();
    env.sync(library, 1).await;
    env.read_write(library).await;
    let folder = env.node(library, "f").await;
    queue_folder(&env, library, folder).await;

    let at = now();
    env.db()
        .set_away_until(
            library,
            AwayReason::Throttled,
            at - time::Duration::minutes(7),
            Some(at + time::Duration::minutes(10)),
        )
        .await
        .unwrap();
    env.db()
        .note_away_checked(library, at - time::Duration::minutes(6))
        .await
        .unwrap();

    // Five minutes have passed since the last try, but the store's own time has not come.
    let before = env.graph.log().len();
    assert_eq!(send_due(&env.state, at).await, 0);
    assert_eq!(
        env.graph.log().len(),
        before,
        "no request before the store's time"
    );
    assert!(env.db().away(library).await.unwrap().is_some());

    // Past it, the library is tried.
    send_due(&env.state, at + time::Duration::minutes(11)).await;
    assert!(env.graph.log().len() > before, "the probe asked Graph");
    let checked = env
        .db()
        .away(library)
        .await
        .unwrap()
        .map(|away| away.checked_at);
    // Either back (the store took the entry) or tried just now.
    // PostgreSQL keeps microseconds.
    if let Some(checked) = checked {
        let tried = at + time::Duration::minutes(11);
        assert!(
            checked
                .is_some_and(|checked| (checked - tried).abs() < time::Duration::milliseconds(1)),
            "{checked:?}"
        );
    }
}

#[tokio::test]
async fn sharepoint_strict_away_is_not_cleared_by_a_read() {
    let env = Env::new().await;
    let library = env.sharepoint_library().await;
    env.graph
        .add_file(&env.drive, &env.root, "a.txt", b"alpha")
        .unwrap();
    env.sync(library, 1).await;
    env.read_write(library).await;

    env.db()
        .set_away(library, AwayReason::CheckOut, now())
        .await
        .unwrap();
    env.sync(library, 2).await;
    let away = env.db().away(library).await.unwrap().unwrap();
    assert_eq!(
        away.reason,
        AwayReason::CheckOut,
        "a read says nothing of a strict setting"
    );

    // One away because SharePoint could not be reached is back after a read.
    env.db()
        .set_away(library, AwayReason::Unreachable, now())
        .await
        .unwrap();
    env.sync(library, 3).await;
    assert_eq!(env.db().away(library).await.unwrap(), None);
}

#[tokio::test]
async fn send_due_skips_kinds_not_built() {
    let _turn = BUILT_LOCK.lock().await;
    let env = Env::new().await;
    // Only the kinds whose track is not built yet (the file share's is).
    let mut libraries = Vec::new();
    if !server::write_queue::QueueKind::FileShare.built() {
        libraries.push(env.share_library().await);
    }
    if !server::write_queue::QueueKind::GitHub.built() {
        libraries.push(env.github_library().await);
    }
    for &library in &libraries {
        env.read_write(library).await;
        queue_folder(&env, library, library).await;
    }
    assert_eq!(
        send_due(&env.state, now() + time::Duration::hours(1)).await,
        0
    );
    for &library in &libraries {
        assert_eq!(
            env.scalar(
                "select count(*) from source_ops where library_id = $1",
                library.0
            )
            .await,
            1
        );
        assert_eq!(env.db().away(library).await.unwrap(), None);
    }
}

// --- A built file-share or GitHub kind, before its track is merged ---

/// Held by every test that turns a kind on (or needs it off): the override is the process's.
static BUILT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Turns `kind` on for the test and off again when it ends, even if it fails.
struct Built(server::write_queue::QueueKind);

impl Built {
    fn on(kind: server::write_queue::QueueKind) -> Built {
        server::write_queue::set_built_for_tests(kind, true);
        Built(kind)
    }
}

impl Drop for Built {
    fn drop(&mut self) {
        server::write_queue::set_built_for_tests(self.0, false);
    }
}

/// A document in the read-write library `library` with `first` staged for it: its node.
async fn staged_document(env: &Env, library: NodeId, first: &BlobRef) -> DocId {
    let doc = DocId(Uuid::new_v4());
    env.server
        .create_document(doc, "a.txt", Editor::Text, &env.admin)
        .await;
    sqlx::query("update nodes set parent_id = $1 where id = $2")
        .bind(library.0)
        .bind(doc.0)
        .execute(env.db().test_pool())
        .await
        .unwrap();
    env.db().pin_cached(first, now()).await.unwrap();
    env.db()
        .stage_write(&NewPendingWrite {
            node: NodeId(doc.0),
            library,
            path: "a.txt",
            blob: *first,
            base_tag: None,
            seen_revision: None,
            by: env.admin.id,
            flush: false,
            room: false,
            now: now(),
        })
        .await
        .unwrap();
    doc
}

async fn checkpoint_accepted_and_limited(kind: SourceKind, queue: QueueKind) {
    let _turn = BUILT_LOCK.lock().await;
    let env = Env::new().await;
    let library = match kind {
        SourceKind::Share => env.share_library().await,
        _ => env.github_library().await,
    };
    env.read_write(library).await;
    let first = BlobRef {
        sha256: [1; 32],
        size: 5,
    };
    let second = BlobRef {
        sha256: [2; 32],
        size: 6,
    };
    let doc = staged_document(&env, library, &first).await;

    // Refused while the kind is not built (a track that is built has nothing to refuse).
    if !queue.built() {
        let refused =
            server::source_write::checkpoint_for_tests(&env.state, doc, second, env.admin.id).await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.contains("does not take changes")),
            "not built: {refused:?}"
        );
    }

    let _built = Built::on(queue);
    server::source_write::checkpoint_for_tests(&env.state, doc, second, env.admin.id)
        .await
        .unwrap();
    let pending = env
        .db()
        .pending_write(NodeId(doc.0))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pending.blob, second,
        "the checkpoint is the file's pending write"
    );
    assert_eq!(
        env.scalar(
            "select count(*) from source_writes where node_id = $1 and seq is not null",
            doc.0
        )
        .await,
        1,
        "and it is in the library's queue"
    );

    // The upload path and the checkpoint path meet the same limit, and a file over it is refused
    // by the checkpoint.
    let (upload, checkpoint) = server::source_write::write_limits_for_tests(&env.state, library)
        .await
        .unwrap();
    assert_eq!(upload, checkpoint);
    // The server's largest file, and for GitHub no more than its 50 MiB (D176).
    let largest = env.state.config().max_file_bytes;
    let expected = if queue == QueueKind::GitHub {
        largest.min(50 * 1024 * 1024)
    } else {
        largest
    };
    assert_eq!(upload, expected);
    let at_limit = BlobRef {
        sha256: [3; 32],
        size: checkpoint,
    };
    server::source_write::checkpoint_for_tests(&env.state, doc, at_limit, env.admin.id)
        .await
        .unwrap();
    let over = BlobRef {
        sha256: [4; 32],
        size: checkpoint + 1,
    };
    let too_large =
        server::source_write::checkpoint_for_tests(&env.state, doc, over, env.admin.id).await;
    assert!(
        too_large.as_ref().is_err_and(|e| e.contains("too large")),
        "{too_large:?}"
    );
}

#[tokio::test]
async fn a_built_share_librarys_checkpoint_is_accepted_and_limited() {
    checkpoint_accepted_and_limited(SourceKind::Share, QueueKind::FileShare).await;
}

#[tokio::test]
async fn a_built_github_librarys_checkpoint_is_accepted_and_limited() {
    checkpoint_accepted_and_limited(SourceKind::Github, QueueKind::GitHub).await;
}

// --- Task 4: holding, the disk check, switching and the listing ---

#[tokio::test]
async fn disk_check_needs_a_tenth_more() {
    let env = Env::new().await;
    env.state.set_free_bytes_for_tests(Some(1099));
    assert_eq!(
        server::source_switch::disk_check_for_tests(&env.state, 1000).await,
        Err(Some((1100, 1099)))
    );
    env.state.set_free_bytes_for_tests(Some(1100));
    assert_eq!(
        server::source_switch::disk_check_for_tests(&env.state, 1000).await,
        Ok(())
    );
}

#[tokio::test]
async fn a_read_write_share_librarys_files_are_kept_not_cached() {
    let env = Env::new().await;
    let library = env.share_library().await;
    env.share.put("one.txt", b"first file");
    env.share.put("two.txt", b"second file");
    env.share.put("three.txt", b"third file");
    env.sync(library, 1).await;
    let cached = env.db().cached_bytes().await.unwrap();
    env.read_write(library).await;

    assert_eq!(server::sharepoint_hold::hold_due(&env.state).await, 3);
    let held = env.db().holding(library).await.unwrap();
    assert_eq!(held.files, 3);
    assert_eq!(held.files_held, 3);
    for name in ["one.txt", "two.txt", "three.txt"] {
        let node = env.node(library, name).await;
        assert_eq!(
            env.scalar(
                "select count(*) from source_kept k join source_items i on i.content_sha256 = k.sha256 \
                 where i.node_id = $1",
                node.0
            )
            .await,
            1,
            "{name} is kept"
        );
    }
    assert_eq!(
        env.db().cached_bytes().await.unwrap(),
        cached,
        "held bytes are not counted against the cache"
    );
}

#[tokio::test]
async fn a_queued_share_entry_is_protected_from_the_listing() {
    let env = Env::new().await;
    let library = env.share_library().await;
    env.share.put("a.txt", b"alpha");
    env.sync(library, 1).await;
    env.read_write(library).await;
    let file = env.node(library, "a.txt").await;

    // A rename made here and not yet sent: the share still has the old name.
    sqlx::query("update nodes set name = 'b.txt' where id = $1")
        .bind(file.0)
        .execute(env.db().test_pool())
        .await
        .unwrap();
    env.db()
        .move_source_items(library, "a.txt", "b.txt")
        .await
        .unwrap();
    env.db()
        .queue_op(&NewOp {
            library,
            node: file,
            kind: OpKind::Rename,
            name: Some("b.txt"),
            parent: Some(library),
            old_name: Some("a.txt"),
            old_parent: Some(library),
            base_tag: None,
            by: env.admin.id,
            now: now(),
        })
        .await
        .unwrap();

    env.sync(library, 2).await;
    let node = env.db().node(file).await.unwrap().expect("the node stays");
    assert_eq!(node.name, "b.txt");
    assert!(!node.deleted, "the node is not deleted");
    assert_eq!(
        env.node(library, "b.txt").await,
        file,
        "its row keeps the new name"
    );
}

#[tokio::test]
async fn queue_status_matches_the_sharepoint_answer() {
    let env = Env::new().await;
    let library = env.sharepoint_library().await;
    env.graph.add_folder(&env.drive, &env.root, "f").unwrap();
    env.graph.add_folder(&env.drive, &env.root, "g").unwrap();
    env.sync(library, 1).await;
    env.read_write(library).await;
    for name in ["f", "g"] {
        let folder = env.node(library, name).await;
        queue_folder(&env, library, folder).await;
    }
    let since = time::macros::datetime!(2026-12-01 10:00:00 UTC);
    env.db()
        .set_away(library, AwayReason::CheckOut, since)
        .await
        .unwrap();

    let (status, mut answer) = env
        .call(
            Method::GET,
            &format!("/api/libraries/{}/source", library.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    // The times of the reads change from run to run.
    for key in ["last_synced_at", "last_checked_at", "next_check_at"] {
        assert!(answer.get(key).is_some(), "{key} is answered");
        answer[key] = Value::Null;
    }
    assert_eq!(
        answer,
        json!({
            "kind": "sharepoint",
            "mode": "read_write",
            "holding": {
                "files": 0,
                "files_held": 0,
                "bytes": 0,
                "bytes_held": 0,
                "version_bytes": 0,
                "ready": true,
                "out_of_room": false,
            },
            "write_state": "away",
            "away_since": "2026-12-01T10:00:00Z",
            "away_reason": "check_out",
            "write_error": "This library requires files to be checked out before editing in SharePoint, so ShareCraft can only read it. A SharePoint owner can turn off Require check out in the library's versioning settings. Turn the setting off in SharePoint, or discard the waiting changes and switch the library back to read-only.",
            "writes": { "saving": 2, "failed": 0 },
            "library_name": "Documents",
            "site": "team",
            "web_url": "https://fake.sharepoint.com/sites/team/Documents",
            "approved": true,
            "show_restricted": false,
            "state": "ok",
            "last_synced_at": null,
            "last_checked_at": null,
            "last_error": null,
            "files": 0,
            "bytes": 0,
            "hidden": 0,
            "hidden_by": {
                "archived": 0,
                "flagged": 0,
                "links": 0,
                "long": 0,
                "names": 0,
                "offline": 0,
                "packages": 0,
                "restricted": 0,
                "size": 0,
                "submodules": 0,
                "system": 0,
                "types": 0,
                "unreadable": 0,
            },
            "poll_seconds": 300,
            "next_check_at": null,
        })
    );
}
