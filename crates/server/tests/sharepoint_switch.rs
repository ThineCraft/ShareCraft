//! Switching a SharePoint library to read and write after the settings, disk and write checks,
//! and back, through the routes, against the fake Graph and a real database. Every id and secret
//! here is made up, and no Microsoft service is called.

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
use fake_graph::{Config, FakeGraph, FakeSettings};
use records::{GraphItem, GraphKind, NewOp, OpKind, Principal};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::source_sync::sync_once;
use time::OffsetDateTime;
use uuid::Uuid;

/// The address of the approved library, as the page of its SharePoint site shows it.
const WEB_URL: &str = "https://fake.sharepoint.com/sites/team/Documents";

/// The sentences of the design, word for word.
const CHECK_OUT: &str = "This library requires files to be checked out before editing in SharePoint, so ShareCraft can only read it. A SharePoint owner can turn off Require check out in the library's versioning settings.";
const APPROVAL: &str = "This library requires content approval, so ShareCraft can only read it. A SharePoint owner can turn off Require content approval in the library's versioning settings.";
const MINOR: &str = "This library keeps draft (minor) versions, so ShareCraft can only read it. A SharePoint owner can choose major versions only in the library's versioning settings.";
const REQUIRED: &str = "This library has required columns, so ShareCraft can only read it. A SharePoint owner can make the columns optional in the library settings.";

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    /// An owner of the site who is not an administrator.
    manager: TestUser,
    state: AppState,
    site: NodeId,
    approval: Uuid,
    drive: String,
    root: String,
    start: OffsetDateTime,
}

impl Env {
    /// A server, the fake Graph with an empty library whose grant may write, a tenant and the
    /// library approved.
    async fn new() -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
        })
        .await;
        let admin = server.admin("Ada Admin").await;
        let manager = server.user("Mona Manager").await;
        let state = server.app_state().await;
        let library = common::Site::library(&server).await;
        let site = server
            .records_db()
            .node(library)
            .await
            .unwrap()
            .unwrap()
            .site;
        server
            .records_db()
            .set_node_access(admin.id, site, Principal::User(manager.id), Some("owner"))
            .await
            .unwrap();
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
            Some(json!({ "tenant": tenant, "address": WEB_URL })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let approval: Uuid = answer["id"].as_str().unwrap().parse().unwrap();
        // The fake's grants read to begin with; these tests are about libraries that may write
        // unless one says otherwise.
        assert!(fake.set_grant_role("team", "write"));
        Env {
            server,
            fake,
            admin,
            manager,
            state,
            site,
            approval,
            drive,
            root,
            start: OffsetDateTime::now_utc(),
        }
    }

    async fn call(
        &self,
        user: &TestUser,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        call(&self.server, user, method, path, body).await
    }

    /// Connects a read-only library named `name` to the whole approved library.
    async fn connected(&self, name: &str) -> NodeId {
        let (status, answer) = self
            .call(
                &self.manager,
                Method::POST,
                &format!("/api/sites/{}/libraries/sharepoint", self.site.0),
                Some(json!({ "name": name, "approval": self.approval })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        NodeId(answer["id"].as_str().unwrap().parse().unwrap())
    }

    /// `POST /api/sites/{id}/libraries/sharepoint` with a mode, as `user`.
    async fn connect_with_mode(
        &self,
        user: &TestUser,
        name: &str,
        mode: &str,
    ) -> (StatusCode, Value) {
        self.call(
            user,
            Method::POST,
            &format!("/api/sites/{}/libraries/sharepoint", self.site.0),
            Some(json!({ "name": name, "approval": self.approval, "mode": mode })),
        )
        .await
    }

    /// `PATCH /api/libraries/{id}/source {mode}` as `user`.
    async fn switch(&self, user: &TestUser, library: NodeId, mode: &str) -> (StatusCode, Value) {
        self.call(
            user,
            Method::PATCH,
            &source_route(library),
            Some(json!({ "mode": mode })),
        )
        .await
    }

    async fn sync(&self, library: NodeId) {
        sync_once(
            &self.state,
            library,
            self.start + time::Duration::seconds(5),
        )
        .await
        .unwrap();
    }

    async fn mode_of(&self, library: NodeId) -> String {
        self.server
            .records_db()
            .source_of(library)
            .await
            .unwrap()
            .unwrap()
            .0
            .mode
            .as_str()
            .to_owned()
    }

    async fn libraries(&self) -> i64 {
        sqlx::query_scalar("select count(*) from library_sources where kind = 'sharepoint'")
            .fetch_one(self.server.records_db().test_pool())
            .await
            .unwrap()
    }

    /// The detail of the first event of `kind`, waited for.
    async fn event(&self, kind: &str) -> Value {
        let deadline = tokio::time::Instant::now() + common::TIMEOUT;
        loop {
            let found = self.server.records_db().events_of_kind(kind).await.unwrap();
            if let Some(first) = found.into_iter().next() {
                return first.detail;
            }
            assert!(tokio::time::Instant::now() < deadline, "no {kind} event");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The names the write check made files by, from what the fake was asked.
    fn check_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .fake
            .log()
            .into_iter()
            .filter_map(|entry| {
                let at = entry.path.find(".sharecraft-write-check-")?;
                let rest = entry.path.get(at..)?;
                let end = rest.find(".tmp")? + ".tmp".len();
                rest.get(..end).map(str::to_owned)
            })
            .collect();
        names.dedup();
        names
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

fn source_route(library: NodeId) -> String {
    format!("/api/libraries/{}/source", library.0)
}

#[tokio::test]
async fn only_administrators_switch() {
    let env = Env::new().await;
    let library = env.connected("Team").await;
    let (status, answer) = env.switch(&env.manager, library, "read_write").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["error"], "read_write_admin_only");
    assert_eq!(env.mode_of(library).await, "read_only");
    // Nothing was asked of SharePoint.
    assert_eq!(env.fake.writes(), 0);
    assert!(env.check_names().is_empty());

    // Connecting read and write is the same: refused before anything is made.
    let (status, answer) = env
        .connect_with_mode(&env.manager, "Writable", "read_write")
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["error"], "read_write_admin_only");
    assert_eq!(env.libraries().await, 1);
    assert!(env.check_names().is_empty());

    // A mode that is none of the two is a bad request, for anyone.
    let (status, answer) = env.switch(&env.admin, library, "write").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "invalid_request");

    // An administrator switches it.
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["mode"], "read_write");
    assert_eq!(env.mode_of(library).await, "read_write");
}

#[tokio::test]
async fn read_role_is_refused_naming_the_role() {
    let env = Env::new().await;
    assert!(env.fake.set_grant_role("team", "read"));
    let library = env.connected("Team").await;
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "sharepoint_write_check_failed");
    assert_eq!(
        answer["message"],
        "ShareCraft's app may only read this site. Run Grant access again and choose Read and write."
    );
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .contains("Read and write")
    );
    assert_eq!(env.mode_of(library).await, "read_only");
    assert!(
        env.server
            .records_db()
            .events_of_kind("source.mode_changed")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn check_out_library_is_refused_with_the_sentence() {
    let env = Env::new().await;
    env.fake.set_library_settings(
        &env.drive,
        FakeSettings {
            check_out: true,
            ..FakeSettings::default()
        },
    );
    let library = env.connected("Team").await;
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "sharepoint_library_strict");
    assert_eq!(answer["message"], CHECK_OUT);
    assert_eq!(env.mode_of(library).await, "read_only");
    // Graph cannot say this setting, so the write check made a file and found it out from the
    // answer; the file is deleted again.
    assert_eq!(env.check_names().len(), 1, "the write check was reached");
    assert_no_check_file(&env);
    assert!(env.fake.recycle_bin(&env.drive).is_empty());
}

#[tokio::test]
async fn approval_minor_and_required_are_refused() {
    let env = Env::new().await;
    let library = env.connected("Team").await;
    let cases = [
        (
            FakeSettings {
                approval: true,
                ..FakeSettings::default()
            },
            APPROVAL,
        ),
        (
            FakeSettings {
                minor_versions: true,
                ..FakeSettings::default()
            },
            MINOR,
        ),
        (
            FakeSettings {
                required_column: true,
                ..FakeSettings::default()
            },
            REQUIRED,
        ),
    ];
    for (at, (settings, sentence)) in cases.into_iter().enumerate() {
        env.fake.set_library_settings(&env.drive, settings);
        let (status, answer) = env.switch(&env.admin, library, "read_write").await;
        assert_eq!(status, StatusCode::CONFLICT, "{settings:?}: {answer}");
        assert_eq!(answer["error"], "sharepoint_library_strict");
        assert_eq!(answer["message"], sentence, "{settings:?}");
        assert_eq!(env.mode_of(library).await, "read_only");
        // Approval and minor versions are found out from the write answer (a file was made and
        // deleted again); required columns are in the library's list, so nothing is written.
        let reached = if at < 2 { at + 1 } else { 2 };
        assert_eq!(env.check_names().len(), reached, "{settings:?}");
        assert_no_check_file(&env);
        assert!(env.fake.recycle_bin(&env.drive).is_empty());
    }
}

#[tokio::test]
async fn a_failed_second_write_deletes_the_check_file() {
    let env = Env::new().await;
    env.fake.fail_replaces(Some(412));
    let library = env.connected("Team").await;
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "sharepoint_write_check_failed");
    assert_eq!(
        answer["message"],
        "The item changed in SharePoint meanwhile."
    );
    assert_eq!(env.mode_of(library).await, "read_only");
    assert_eq!(env.check_names().len(), 1, "the file was made");
    assert_no_check_file(&env);
    assert!(env.fake.recycle_bin(&env.drive).is_empty());
}

#[tokio::test]
async fn a_failed_delete_leaves_the_file_and_the_library_read_only() {
    let env = Env::new().await;
    env.fake.fail_deletes(Some(423));
    let library = env.connected("Team").await;
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "sharepoint_write_check_failed");
    assert_eq!(
        answer["message"],
        "The file is locked or checked out in SharePoint."
    );
    assert_eq!(env.mode_of(library).await, "read_only");
    // The check file could not be removed: it stays in the library (hidden from listings).
    let names = env.check_names();
    assert_eq!(names.len(), 1);
    assert!(env.fake.child(&env.drive, &env.root, &names[0]).is_some());
    assert!(
        env.server
            .records_db()
            .events_of_kind("source.mode_changed")
            .await
            .unwrap()
            .is_empty()
    );

    // Well again, the switch is tried again and the new check leaves nothing of its own.
    env.fake.fail_deletes(None);
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(env.check_names().len(), 2);
}

#[tokio::test]
async fn a_refused_request_changes_nothing_else() {
    let env = Env::new().await;
    let library = env.connected("Team").await;
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, _) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/settings/microsoft365/libraries/{}", env.approval),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, answer) = env
        .call(
            &env.admin,
            Method::PATCH,
            &source_route(library),
            Some(json!({ "mode": "read_only", "show_restricted": true })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "sharepoint_not_approved");
    assert_eq!(env.mode_of(library).await, "read_write");
}

#[tokio::test]
async fn not_enough_disk_names_both_numbers() {
    let env = Env::new().await;
    env.fake
        .add_file(&env.drive, &env.root, "big.bin", &[7u8; 1000])
        .unwrap();
    let library = env.connected("Team").await;
    env.sync(library).await;
    assert_eq!(
        env.server
            .records_db()
            .holding(library)
            .await
            .unwrap()
            .bytes,
        1000
    );
    env.state.set_free_bytes_for_tests(Some(1000));
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{answer}");
    assert_eq!(answer["error"], "not_enough_disk");
    assert_eq!(answer["needed"], 1100);
    assert_eq!(answer["free"], 1000);
    assert_eq!(env.mode_of(library).await, "read_only");
    // The disk is judged before SharePoint is written to.
    assert_eq!(env.fake.writes(), 0);

    // Room for the library and a tenth more.
    env.state.set_free_bytes_for_tests(Some(1100));
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(env.mode_of(library).await, "read_write");
}

#[tokio::test]
async fn write_check_leaves_nothing() {
    let env = Env::new().await;
    let library = env.connected("Team").await;
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["mode"], "read_write");
    assert_eq!(answer["write_check"], "clean");
    assert_no_check_file(&env);
    assert!(env.fake.recycle_bin(&env.drive).is_empty());
    // The check wrote, rewrote and deleted one file.
    assert_eq!(env.check_names().len(), 1);
    assert_eq!(
        env.event("source.mode_changed").await,
        json!({ "mode": "read_write" })
    );
    assert_eq!(
        env.event("sharepoint.write_check").await,
        json!({ "recycle_bin": false })
    );
    // Asked for again, nothing changes and nothing is written.
    let writes = env.fake.writes();
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(env.fake.writes(), writes);
}

#[tokio::test]
async fn permanent_delete_refused_leaves_one_in_recycle_bin() {
    let env = Env::new().await;
    env.fake.set_permanent_delete(false);
    let library = env.connected("Team").await;
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["mode"], "read_write");
    assert_eq!(answer["write_check"], "recycle_bin");
    assert_no_check_file(&env);
    assert_eq!(env.fake.recycle_bin(&env.drive).len(), 1);
    assert_eq!(
        env.event("sharepoint.write_check").await,
        json!({ "recycle_bin": true })
    );
}

#[tokio::test]
async fn connect_read_write_checks_quota() {
    let env = Env::new().await;
    env.fake
        .add_file(&env.drive, &env.root, "big.bin", &[7u8; 1000])
        .unwrap();
    // Nothing is listed yet at connect: the root folder's size stands for the library's.
    env.state.set_free_bytes_for_tests(Some(1000));
    let (status, answer) = env
        .connect_with_mode(&env.admin, "Writable", "read_write")
        .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{answer}");
    assert_eq!(answer["error"], "not_enough_disk");
    assert_eq!(answer["needed"], 1100);
    assert_eq!(answer["free"], 1000);
    assert_eq!(env.libraries().await, 0, "nothing is made");
    assert_eq!(env.fake.writes(), 0);

    env.state.set_free_bytes_for_tests(Some(5000));
    let (status, answer) = env
        .connect_with_mode(&env.admin, "Writable", "read_write")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["source"]["mode"], "read_write");
    assert_eq!(answer["source"]["write_check"], "clean");
    assert_eq!(env.libraries().await, 1);
    assert_no_check_file(&env);
    assert_eq!(
        env.event("source.mode_changed").await,
        json!({ "mode": "read_write" })
    );
}

#[tokio::test]
async fn connect_read_write_ignores_the_rest_of_the_site() {
    let env = Env::new().await;
    // SharePoint's quota counts the whole site; an empty library still needs no room.
    env.fake.set_other_site_storage(400 * 1024 * 1024 * 1024);
    env.state.set_free_bytes_for_tests(Some(1000));
    let (status, answer) = env
        .connect_with_mode(&env.admin, "Empty", "read_write")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["source"]["mode"], "read_write");
}

#[tokio::test]
async fn connect_read_write_folder_counts_only_the_folder() {
    let env = Env::new().await;
    env.fake
        .add_file(&env.drive, &env.root, "big.bin", &[7u8; 5000])
        .unwrap();
    let reports = env
        .fake
        .add_folder(&env.drive, &env.root, "Reports")
        .unwrap();
    let year = env.fake.add_folder(&env.drive, &reports, "2026").unwrap();
    env.fake
        .add_file(&env.drive, &year, "small.bin", &[7u8; 100])
        .unwrap();
    // The folder's 100 bytes and a tenth more; the 5000 outside it do not count.
    env.state.set_free_bytes_for_tests(Some(109));
    let (status, answer) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/sites/{}/libraries/sharepoint", env.site.0),
            Some(json!({
                "name": "Reports", "approval": env.approval, "mode": "read_write", "folder": "Reports",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{answer}");
    assert_eq!(answer["needed"], 110);

    env.state.set_free_bytes_for_tests(Some(110));
    let (status, answer) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/sites/{}/libraries/sharepoint", env.site.0),
            Some(json!({
                "name": "Reports", "approval": env.approval, "mode": "read_write", "folder": "Reports",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
}

#[tokio::test]
async fn back_to_read_only_refused_while_changes_wait() {
    let env = Env::new().await;
    env.fake
        .add_file(&env.drive, &env.root, "a.txt", b"a")
        .unwrap();
    let library = env.connected("Team").await;
    env.sync(library).await;
    let node = env
        .server
        .records_db()
        .source_items(library)
        .await
        .unwrap()
        .into_iter()
        .find(|item| item.path == "a.txt")
        .unwrap()
        .node;
    let (status, answer) = env.switch(&env.admin, library, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let seq = env
        .server
        .records_db()
        .queue_op(&NewOp {
            library,
            node,
            kind: OpKind::Delete,
            name: None,
            parent: None,
            old_name: None,
            old_parent: None,
            base_tag: None,
            by: env.admin.id,
            now: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    // An owner who is not an administrator is refused for the entry waiting, not for who they are.
    let (status, answer) = env.switch(&env.manager, library, "read_only").await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "source_writes_pending");
    assert_eq!(env.mode_of(library).await, "read_write");

    assert!(env.server.records_db().finish_op(seq).await.unwrap());
    let (status, answer) = env.switch(&env.manager, library, "read_only").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["mode"], "read_only");
    assert_eq!(env.mode_of(library).await, "read_only");
    assert_eq!(
        env.event("source.mode_changed").await,
        json!({ "mode": "read_write" })
    );
}

#[tokio::test]
async fn check_file_is_hidden_as_system() {
    let item = |id: &str, name: &str, kind: GraphKind, is_root: bool| GraphItem {
        id: id.to_owned(),
        parent_id: (!is_root).then(|| "ROOT".to_owned()),
        name: name.to_owned(),
        kind,
        size: 16,
        etag: None,
        quick_xor: None,
        mtime_ns: Some(1),
        is_root,
        deleted: false,
        own_permissions: false,
        flagged: false,
        checked_out_by: None,
        modified_by: None,
        web_url: None,
    };
    let items = [
        item("ROOT", "root", GraphKind::Folder, true),
        item(
            "C1",
            ".sharecraft-write-check-0b6a2f64-3c1e-4b52-9f0e-8a6d5c4b3a21.tmp",
            GraphKind::File,
            false,
        ),
        item("F1", "report.docx", GraphKind::File, false),
        // Only the name ShareCraft's check makes is hidden.
        item(
            "F2",
            ".sharecraft-write-check-notes.txt",
            GraphKind::File,
            false,
        ),
    ];
    let built = server::graph_source::entries_of(&items, None, false).unwrap();
    let shown: Vec<&str> = built.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        shown,
        vec![".sharecraft-write-check-notes.txt", "report.docx"]
    );
    assert_eq!(built.hidden.system, 1);
}

fn assert_no_check_file(env: &Env) {
    for name in env.check_names() {
        assert_eq!(
            env.fake.child(&env.drive, &env.root, &name),
            None,
            "{name} is still in SharePoint"
        );
    }
}
