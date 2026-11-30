//! Connecting a library to SharePoint and managing the connection through the routes, against
//! the fake Graph and a real database. Every id and secret here is made up, and no Microsoft
//! service is called.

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
use fake_graph::{Config, FakeGraph};
use records::{Principal, SourceState};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::source_sync::{SyncReport, next_graph_check, sync_once};
use time::OffsetDateTime;
use uuid::Uuid;

/// The address of the approved library, as the page of its SharePoint site shows it.
const WEB_URL: &str = "https://fake.sharepoint.com/sites/team/Documents";

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    /// An owner of the site who is not an administrator: a site manager.
    manager: TestUser,
    viewer: TestUser,
    state: AppState,
    site: NodeId,
    approval: Uuid,
    drive: String,
    root: String,
    start: OffsetDateTime,
}

impl Env {
    /// A server, the fake Graph with an empty library, a tenant and the library approved.
    async fn new() -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
        })
        .await;
        let admin = server.admin("Ada Admin").await;
        let manager = server.user("Mona Manager").await;
        let viewer = server.user("Vic Viewer").await;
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
        Env {
            server,
            fake,
            admin,
            manager,
            viewer,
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

    /// `POST /api/sites/{id}/libraries/sharepoint` as `user`.
    async fn connect_as(&self, user: &TestUser, body: Value) -> (StatusCode, Value) {
        self.call(
            user,
            Method::POST,
            &format!("/api/sites/{}/libraries/sharepoint", self.site.0),
            Some(body),
        )
        .await
    }

    /// Connects a library named `name` to the approved library (or a folder of it) as the
    /// site manager.
    async fn connect(&self, name: &str, folder: Option<&str>) -> (StatusCode, Value) {
        let mut body = json!({ "name": name, "approval": self.approval });
        if let Some(folder) = folder {
            body["folder"] = json!(folder);
        }
        self.connect_as(&self.manager, body).await
    }

    async fn connected(&self, name: &str, folder: Option<&str>) -> NodeId {
        let (status, answer) = self.connect(name, folder).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        NodeId(answer["id"].as_str().unwrap().parse().unwrap())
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
    async fn sync(
        &self,
        library: NodeId,
        seconds: i64,
    ) -> Result<Option<SyncReport>, server::source_sync::SyncError> {
        sync_once(
            &self.state,
            library,
            self.start + time::Duration::seconds(seconds),
        )
        .await
    }

    async fn status(&self, library: NodeId) -> records::SourceStatus {
        self.server
            .records_db()
            .source_of(library)
            .await
            .unwrap()
            .unwrap()
            .1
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

    async fn in_bin(&self, node: NodeId) -> bool {
        self.server
            .records_db()
            .node(node)
            .await
            .unwrap()
            .is_some_and(|node| node.deleted)
    }

    async fn item_node(&self, library: NodeId, path: &str) -> NodeId {
        self.server
            .records_db()
            .source_items(library)
            .await
            .unwrap()
            .into_iter()
            .find(|item| item.path == path)
            .unwrap_or_else(|| panic!("no source item at {path}"))
            .node
    }

    async fn quiet_polls(&self, library: NodeId) -> i32 {
        sqlx::query_scalar("select quiet_polls from source_graph where library_id = $1")
            .bind(library.0)
            .fetch_one(self.server.records_db().test_pool())
            .await
            .unwrap()
    }

    /// The seconds from `t` after the start to the library's next check.
    async fn next_check_in(&self, library: NodeId, t: i64) -> i64 {
        let next = self.status(library).await.next_check_at.unwrap();
        (next - (self.start + time::Duration::seconds(t))).whole_seconds()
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

async fn sharepoint_libraries(env: &Env) -> i64 {
    sqlx::query_scalar("select count(*) from library_sources where kind = 'sharepoint'")
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn connect_requires_approval() {
    let env = Env::new().await;
    // An approval that is not there, a person who may not make libraries, and the same request
    // done properly.
    let (status, answer) = env
        .connect_as(
            &env.manager,
            json!({ "name": "Nowhere", "approval": Uuid::new_v4() }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "sharepoint_not_approved");
    assert_eq!(sharepoint_libraries(&env).await, 0);

    let (status, answer) = env
        .connect_as(
            &env.viewer,
            json!({ "name": "Not mine", "approval": env.approval }),
        )
        .await;
    assert!(
        matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
        "{status} {answer}"
    );
    assert_eq!(sharepoint_libraries(&env).await, 0);

    let (status, answer) = env.connect("Team files", None).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["source"]["kind"], "sharepoint");
    assert_eq!(answer["source"]["mode"], "read_only");
    assert_eq!(answer["source"]["poll_seconds"], 120);
    assert_eq!(answer["source"]["show_restricted"], false);
    assert_eq!(sharepoint_libraries(&env).await, 1);
    let library = NodeId(answer["id"].as_str().unwrap().parse().unwrap());
    // Woken for its first read.
    assert!(env.state.sources().take_wake_for_tests(library));

    // A withdrawn approval is not one either.
    let (status, _) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/settings/microsoft365/libraries/{}", env.approval),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, answer) = env.connect("After", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "sharepoint_not_approved");
}

#[tokio::test]
async fn connect_read_write_is_refused() {
    let env = Env::new().await;
    for mode in ["write", ""] {
        let (status, answer) = env
            .connect_as(
                &env.manager,
                json!({ "name": "Writable", "approval": env.approval, "mode": mode }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{mode}: {answer}");
        assert_eq!(answer["error"], "invalid_request");
    }
    // Read and write is for administrators: anyone else is refused before anything is asked
    // (the administrators' side is in sharepoint_switch).
    let (status, answer) = env
        .connect_as(
            &env.manager,
            json!({ "name": "Writable", "approval": env.approval, "mode": "read_write" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["error"], "read_write_admin_only");
    assert_eq!(sharepoint_libraries(&env).await, 0);
    // Read-only, said outright, is what every connection is.
    let (status, answer) = env
        .connect_as(
            &env.manager,
            json!({ "name": "Readable", "approval": env.approval, "mode": "read_only" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["source"]["mode"], "read_only");
    // A folder that is not a path of plain names, or is not a folder.
    let team = env.folder(&env.root, "Team");
    env.file(&team, "a.txt", b"a");
    for folder in ["../Team", "Team/../Team", "Te*am"] {
        let (status, answer) = env.connect("Odd", Some(folder)).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{folder}: {answer}"
        );
        assert_eq!(answer["error"], "invalid_request");
    }
    let (status, answer) = env.connect("Missing", Some("Nowhere")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "sharepoint_folder_not_found");
    let (status, answer) = env.connect("A file", Some("Team/a.txt")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "sharepoint_folder_not_found");
    assert_eq!(sharepoint_libraries(&env).await, 1);
}

#[tokio::test]
async fn overlapping_folder_is_refused() {
    // A folder inside a connected one.
    let env = Env::new().await;
    let team = env.folder(&env.root, "Team");
    let plans = env.folder(&team, "Plans");
    env.file(&plans, "2027.txt", b"next year");
    let other = env.folder(&env.root, "Other");
    env.file(&other, "o.txt", b"o");
    env.connected("Team", Some("Team")).await;
    let (status, answer) = env.connect("Plans", Some("Team/Plans")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "source_exists");
    // The same folder, and the whole library around it.
    let (status, answer) = env.connect("Again", Some("team")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let (status, answer) = env.connect("Whole", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "source_exists");
    // A folder beside it is fine.
    env.connected("Other", Some("Other")).await;
    assert_eq!(sharepoint_libraries(&env).await, 2);

    // A folder around a connected one.
    let env = Env::new().await;
    let team = env.folder(&env.root, "Team");
    let plans = env.folder(&team, "Plans");
    env.file(&plans, "2027.txt", b"next year");
    env.connected("Plans", Some("Team/Plans")).await;
    let (status, answer) = env.connect("Team", Some("Team")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "source_exists");
    assert_eq!(sharepoint_libraries(&env).await, 1);

    // The whole library first: nothing inside it connects after.
    let env = Env::new().await;
    env.folder(&env.root, "Team");
    env.connected("Everything", None).await;
    let (status, answer) = env.connect("Team", Some("Team")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "source_exists");
}

#[tokio::test]
async fn web_url_hidden_from_viewers() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    let library = env.connected("Team files", None).await;
    env.sync(library, 0).await.unwrap();
    env.server
        .records_db()
        .set_node_access(
            env.admin.id,
            library,
            Principal::User(env.viewer.id),
            Some("viewer"),
        )
        .await
        .unwrap();

    for user in [&env.admin, &env.manager] {
        let (status, answer) = env
            .call(user, Method::GET, &source_route(library), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["web_url"], WEB_URL);
        assert_eq!(answer["library_name"], "Documents");
        assert_eq!(answer["site"], "team");
    }
    let (status, answer) = env
        .call(&env.viewer, Method::GET, &source_route(library), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["web_url"], Value::Null);
    assert!(!answer.to_string().contains("sharepoint.com"), "{answer}");
    // What the viewer may know: the library's name, where it is kept in step, what it hides.
    assert_eq!(answer["library_name"], "Documents");
    assert_eq!(answer["kind"], "sharepoint");
    assert_eq!(answer["state"], "ok");
    assert_eq!(answer["files"], 1);
    assert_eq!(answer["hidden"], 0);
    assert!(answer["hidden_by"].is_object(), "{answer}");
    assert_eq!(answer["show_restricted"], false);
}

#[tokio::test]
async fn the_file_details_say_who_checked_it_out_and_only_owners_get_the_address() {
    let env = Env::new().await;
    let id = env.file(&env.root, "a.txt", b"a");
    env.file(&env.root, "b.txt", b"b");
    let library = env.connected("Team files", None).await;
    env.sync(library, 0).await.unwrap();
    env.server
        .records_db()
        .set_node_access(
            env.admin.id,
            library,
            Principal::User(env.viewer.id),
            Some("viewer"),
        )
        .await
        .unwrap();
    let node = env.item_node(library, "a.txt").await;
    let other = env.item_node(library, "b.txt").await;
    let detail = |user: &TestUser, node: NodeId| {
        let route = format!("/api/docs/{}", node.0);
        let user = user.clone();
        let env = &env;
        async move {
            let (status, answer) = env.call(&user, Method::GET, &route, None).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            answer["external"].clone()
        }
    };

    // Nobody has it checked out yet; the owners are given the address, the viewer is not.
    let address = format!("{WEB_URL}/a.txt");
    for user in [&env.admin, &env.manager] {
        let external = detail(user, node).await;
        assert_eq!(external["sharepoint_url"], address.as_str());
        assert!(external.get("checked_out_by").is_none(), "{external}");
    }
    let external = detail(&env.viewer, node).await;
    assert!(external.get("sharepoint_url").is_none(), "{external}");

    // Checked out in SharePoint: everyone who can read the file is told by whom.
    env.fake
        .set_checked_out_by(&env.drive, &id, Some("Grace Hopper"));
    env.sync(library, 1).await.unwrap();
    for user in [&env.admin, &env.manager, &env.viewer] {
        let external = detail(user, node).await;
        assert_eq!(external["checked_out_by"], "Grace Hopper", "{external}");
    }
    let viewer_sees = detail(&env.viewer, node).await;
    assert!(
        !viewer_sees.to_string().contains("sharepoint.com"),
        "{viewer_sees}"
    );
    // Another file is not the one checked out.
    let external = detail(&env.manager, other).await;
    assert!(external.get("checked_out_by").is_none(), "{external}");
    assert_eq!(
        external["sharepoint_url"],
        format!("{WEB_URL}/b.txt").as_str()
    );
}

#[tokio::test]
async fn show_restricted_is_admin_only() {
    let env = Env::new().await;
    let secret = env.folder(&env.root, "Secret");
    env.fake.set_own_permissions(&env.drive, &secret, true);
    env.file(&secret, "private.txt", b"for a few people");
    env.file(&env.root, "public.txt", b"for everyone");
    let library = env.connected("Team files", None).await;
    env.sync(library, 0).await.unwrap();
    assert_eq!(env.children(library).await, ["public.txt"]);
    assert_eq!(env.status(library).await.hidden_detail["restricted"], 1);
    let route = source_route(library);

    // The site manager, who owns the library, can change the poll time but never this.
    let (status, answer) = env
        .call(
            &env.manager,
            Method::PATCH,
            &route,
            Some(json!({ "show_restricted": true })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    let (status, answer) = env
        .call(
            &env.manager,
            Method::PATCH,
            &route,
            Some(json!({ "show_restricted": false, "poll_seconds": 600 })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    let (status, answer) = env
        .call(
            &env.manager,
            Method::PATCH,
            &route,
            Some(json!({ "poll_seconds": 600 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["poll_seconds"], 600);
    assert_eq!(answer["show_restricted"], false);
    // A poll time outside 60 to 86 400 seconds, and what a SharePoint library never has.
    for bad in [
        json!({ "poll_seconds": 59 }),
        json!({ "poll_seconds": 86_401 }),
        json!({ "branch": "main" }),
        json!({ "token": "x" }),
        json!({ "folder": "docs" }),
    ] {
        let (status, answer) = env.call(&env.admin, Method::PATCH, &route, Some(bad)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    }

    // An administrator turns it on; nothing changed in SharePoint, yet the next sync shows the
    // restricted items.
    let (status, answer) = env
        .call(
            &env.admin,
            Method::PATCH,
            &route,
            Some(json!({ "show_restricted": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["show_restricted"], true);
    assert!(env.state.sources().take_wake_for_tests(library));
    assert_eq!(env.status(library).await.state, SourceState::Connecting);
    env.sync(library, 1).await.unwrap().expect("it changed");
    assert_eq!(
        env.children(library).await,
        ["Secret", "public.txt"],
        "shown at the next sync"
    );
    assert_eq!(env.status(library).await.hidden, 0);
    let node = env.item_node(library, "Secret/private.txt").await;

    // And off again: they leave at once, with no grace poll.
    let (status, answer) = env
        .call(
            &env.admin,
            Method::PATCH,
            &route,
            Some(json!({ "show_restricted": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    env.sync(library, 2).await.unwrap().expect("it changed");
    assert_eq!(env.children(library).await, ["public.txt"]);
    assert!(env.in_bin(node).await);
    assert_eq!(env.status(library).await.hidden_detail["restricted"], 1);

    // A request that changes nothing records nothing.
    let (status, _) = env
        .call(
            &env.admin,
            Method::PATCH,
            &route,
            Some(json!({ "show_restricted": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_withdrawn_approval_answers_plainly() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    let library = env.connected("Team files", None).await;
    env.sync(library, 0).await.unwrap();
    let (status, answer) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/settings/microsoft365/libraries/{}", env.approval),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let route = source_route(library);

    let (status, answer) = env.call(&env.manager, Method::GET, &route, None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["state"], "not_connected");
    assert_eq!(answer["approved"], false);
    assert_eq!(answer["library_name"], Value::Null);
    assert_eq!(answer["web_url"], Value::Null);
    assert_eq!(answer["show_restricted"], false);
    assert!(answer["last_error"].as_str().unwrap().contains("approved"));
    // What it showed stays.
    assert_eq!(env.children(library).await, ["a.txt"]);

    let (status, answer) = env
        .call(
            &env.admin,
            Method::PATCH,
            &route,
            Some(json!({ "show_restricted": true })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "sharepoint_not_approved");
    let (status, answer) = env
        .call(
            &env.manager,
            Method::PATCH,
            &route,
            Some(json!({ "poll_seconds": 300 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    // "Update now" is taken, and the sync it wakes stops as not connected, with no error page.
    let (status, answer) = env
        .call(&env.manager, Method::POST, &format!("{route}/sync"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    let result = env.sync(library, 5).await;
    assert!(
        matches!(result, Err(server::source_sync::SyncError::NotConnected(_))),
        "{result:?}"
    );
    assert_eq!(env.status(library).await.state, SourceState::NotConnected);
    // Approving the library again does not bring the connection back.
    let (status, answer) = env.connect("Again", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");

    let (status, answer) = env.call(&env.manager, Method::DELETE, &route, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
}

#[tokio::test]
async fn content_routes_answer_source_read_only() {
    let env = Env::new().await;
    let docs = env.folder(&env.root, "Docs");
    env.file(&docs, "guide.txt", b"guide");
    let library = env.connected("Team files", None).await;
    env.sync(library, 0).await.unwrap();
    let folder = env.item_node(library, "Docs").await;
    let file = env.item_node(library, "Docs/guide.txt").await;
    let before = env.children(library).await;

    for user in [&env.manager, &env.admin] {
        let attempts: Vec<(Method, String, Option<Value>)> = vec![
            (
                Method::POST,
                format!("/api/nodes/{}/children", folder.0),
                Some(json!({ "kind": "folder", "name": "New folder" })),
            ),
            (
                Method::POST,
                "/api/docs".to_owned(),
                Some(json!({ "parent": folder.0.to_string(), "name": "Notes" })),
            ),
            (
                Method::PATCH,
                format!("/api/nodes/{}", file.0),
                Some(json!({ "name": "renamed.txt" })),
            ),
            (
                Method::PATCH,
                format!("/api/nodes/{}", file.0),
                Some(json!({ "parent": library.0.to_string() })),
            ),
            (Method::DELETE, format!("/api/nodes/{}", file.0), None),
            (Method::DELETE, format!("/api/nodes/{}", folder.0), None),
            (
                Method::POST,
                format!("/api/nodes/{}/copy", file.0),
                Some(json!({ "parent": folder.0.to_string(), "name": "copy.txt" })),
            ),
            (
                Method::POST,
                "/api/uploads".to_owned(),
                Some(json!({
                    "parent": folder.0.to_string(),
                    "name": "new.txt",
                    "size": 2,
                    "sha256": "ab".repeat(32),
                })),
            ),
            (
                Method::PATCH,
                format!("/api/nodes/{}", library.0),
                Some(json!({ "name": "Renamed library" })),
            ),
        ];
        for (method, path, body) in attempts {
            let (status, answer) = env.call(user, method.clone(), &path, body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method} {path}: {answer}");
            assert_eq!(answer["error"], "source_read_only", "{method} {path}");
        }
    }
    assert_eq!(env.children(library).await, before);
    assert!(!env.in_bin(file).await);
    // Reading still works.
    let (status, answer) = env
        .call(&env.manager, Method::GET, &source_route(library), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

#[test]
fn the_check_interval_doubles_and_stops_at_half_an_hour_or_the_poll_time() {
    let now = OffsetDateTime::UNIX_EPOCH;
    let after = |poll: u32, quiet: u32| (next_graph_check(now, poll, quiet) - now).whole_seconds();
    let steps: Vec<i64> = (0..8).map(|quiet| after(120, quiet)).collect();
    assert_eq!(steps, [120, 240, 480, 960, 1800, 1800, 1800, 1800]);
    // A poll time longer than the cap is kept, and never doubled past it.
    assert_eq!(after(3600, 0), 3600);
    assert_eq!(after(3600, 5), 3600);
    assert_eq!(after(86_400, 40), 86_400);
    assert_eq!(after(60, 4), 960);
    assert_eq!(after(60, 5), 1800);
}

#[tokio::test]
async fn quiet_polls_back_off_and_reset() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    let library = env.connected("Team files", None).await;

    // The first read changes the library: the next one is a poll time away.
    env.sync(library, 0).await.unwrap().expect("filled");
    assert_eq!(env.quiet_polls(library).await, 0);
    let near = |got: i64, want: i64| (got - want).abs() <= 2;
    let first = env.next_check_in(library, 0).await;
    assert!(near(first, 120), "{first}");

    // Reads that find nothing back off: 240, 480, 960, then the 1 800 seconds cap.
    for (t, want, quiet) in [
        (1, 240, 1),
        (2, 480, 2),
        (3, 960, 3),
        (4, 1800, 4),
        (5, 1800, 5),
    ] {
        assert!(env.sync(library, t).await.unwrap().is_none());
        assert_eq!(env.quiet_polls(library).await, quiet, "after {t}");
        let got = env.next_check_in(library, t).await;
        assert!(near(got, want), "after {t}: {got} not {want}");
    }

    // A read that finds a changed item starts over.
    env.file(&env.root, "b.txt", b"b");
    env.sync(library, 6).await.unwrap().expect("changed");
    assert_eq!(env.quiet_polls(library).await, 0);
    let got = env.next_check_in(library, 6).await;
    assert!(near(got, 120), "{got}");

    // "Update now" starts over.
    for t in [7, 8] {
        env.sync(library, t).await.unwrap();
    }
    assert_eq!(env.quiet_polls(library).await, 2);
    let (status, answer) = env
        .call(
            &env.manager,
            Method::POST,
            &format!("{}/sync", source_route(library)),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(env.quiet_polls(library).await, 0);

    // So does a settings change.
    for t in [9, 10, 11] {
        env.sync(library, t).await.unwrap();
    }
    assert!(env.quiet_polls(library).await >= 2);
    let (status, answer) = env
        .call(
            &env.manager,
            Method::PATCH,
            &source_route(library),
            Some(json!({ "poll_seconds": 300 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(env.quiet_polls(library).await, 0);
    env.sync(library, 12).await.unwrap();
    // The count lives in the table, so a restart keeps it; the new poll time counts.
    let got = env.next_check_in(library, 12).await;
    assert!(near(got, 300), "{got}");
    env.sync(library, 13).await.unwrap();
    let got = env.next_check_in(library, 13).await;
    assert!(near(got, 600), "{got}");
}

#[tokio::test]
async fn disconnect_keeps_items() {
    let env = Env::new().await;
    let docs = env.folder(&env.root, "Docs");
    env.file(&docs, "guide.txt", b"guide");
    env.file(&env.root, "readme.md", b"# Team");
    let library = env.connected("Team files", None).await;
    env.sync(library, 0).await.unwrap();
    let guide = env.item_node(library, "Docs/guide.txt").await;
    let readme = env.item_node(library, "readme.md").await;
    let route = source_route(library);

    // Not a person who only reads.
    env.server
        .records_db()
        .set_node_access(
            env.admin.id,
            library,
            Principal::User(env.viewer.id),
            Some("viewer"),
        )
        .await
        .unwrap();
    let (status, _) = env.call(&env.viewer, Method::DELETE, &route, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, answer) = env.call(&env.manager, Method::DELETE, &route, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    let db = env.server.records_db();
    assert!(db.source_of(library).await.unwrap().is_none());
    assert!(db.graph_state(library).await.unwrap().is_none());
    assert!(db.source_items(library).await.unwrap().is_empty());
    let table: i64 =
        sqlx::query_scalar("select count(*) from source_graph_items where library_id = $1")
            .bind(library.0)
            .fetch_one(db.test_pool())
            .await
            .unwrap();
    assert_eq!(table, 0);
    // The documents are still there, as ordinary documents, in the library's recycle bin like a
    // share's.
    assert!(env.children(library).await.is_empty());
    for node in [guide, readme] {
        assert!(db.node(node).await.unwrap().is_some());
        assert!(env.in_bin(node).await);
    }
    // The library is an ordinary library again, and the folder may be connected anew.
    let (status, answer) = env.call(&env.manager, Method::GET, &route, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    let again = env.connected("Team files again", None).await;
    assert_ne!(again, library);
}

#[tokio::test]
async fn connecting_overlapping_folders_at_once_lets_only_one_in() {
    let env = Env::new().await;
    // Pairs of a folder and a folder inside it, each pair asked for at the same moment.
    let mut names = Vec::new();
    for pair in 0..6 {
        let parent = env.folder(&env.root, &format!("Parent{pair}"));
        env.folder(&parent, &format!("Child{pair}"));
        names.push((format!("Parent {pair}"), format!("Parent{pair}")));
        names.push((format!("Child {pair}"), format!("Parent{pair}/Child{pair}")));
    }
    let asks: Vec<_> = names
        .iter()
        .map(|(name, folder)| env.connect(name, Some(folder)))
        .collect();
    let answers = futures_util::future::join_all(asks).await;
    for pair in answers.chunks(2) {
        let made = pair
            .iter()
            .filter(|(status, _)| *status == StatusCode::CREATED)
            .count();
        let refused = pair
            .iter()
            .filter(|(status, answer)| {
                *status == StatusCode::CONFLICT && answer["error"] == "source_exists"
            })
            .count();
        assert_eq!((made, refused), (1, 1), "{pair:?}");
    }
    assert_eq!(sharepoint_libraries(&env).await, 6);
}

#[tokio::test]
async fn changing_show_restricted_keeps_a_rate_limit() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    let library = env.connected("Team files", None).await;
    env.sync(library, 0).await.unwrap();
    let until = OffsetDateTime::now_utc() + time::Duration::hours(1);
    env.server
        .records_db()
        .rate_limit_source(library, until, "SharePoint asked ShareCraft to wait.", None)
        .await
        .unwrap();

    let (status, answer) = env
        .call(
            &env.admin,
            Method::PATCH,
            &source_route(library),
            Some(json!({ "show_restricted": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    // The wait SharePoint asked for stands; the generation moved, so what is read next is read
    // afresh.
    let status = env.status(library).await;
    assert_eq!(status.state, SourceState::RateLimited);
    assert_eq!(
        status.retry_at.map(|at| at.unix_timestamp()),
        Some(until.unix_timestamp())
    );
    assert!(status.last_error.is_some());
    // The change itself is made, and the library is read afresh when the wait is over.
    let graph = env
        .server
        .records_db()
        .graph_state(library)
        .await
        .unwrap()
        .unwrap();
    assert!(graph.show_restricted);
    assert!(status.next_check_at.is_none());
}

#[tokio::test]
async fn a_library_on_the_home_site_does_not_show_the_host_name() {
    let env = Env::new().await;
    env.file(&env.root, "a.txt", b"a");
    let library = env.connected("Team files", None).await;
    env.sync(library, 0).await.unwrap();
    sqlx::query("update graph_libraries set web_url = $1 where id = $2")
        .bind("https://fake.sharepoint.com/Shared%20Documents")
        .bind(env.approval)
        .execute(env.server.records_db().test_pool())
        .await
        .unwrap();
    env.server
        .records_db()
        .set_node_access(
            env.admin.id,
            library,
            Principal::User(env.viewer.id),
            Some("viewer"),
        )
        .await
        .unwrap();

    let (status, answer) = env
        .call(&env.viewer, Method::GET, &source_route(library), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["web_url"], Value::Null);
    assert_eq!(answer["site"], "Home site");
    assert!(!answer.to_string().contains("sharepoint.com"), "{answer}");
    // The people who may see the address see the same plain name.
    let (_, answer) = env
        .call(&env.admin, Method::GET, &source_route(library), None)
        .await;
    assert_eq!(answer["site"], "Home site");
    assert_eq!(
        answer["web_url"],
        "https://fake.sharepoint.com/Shared%20Documents"
    );
}
