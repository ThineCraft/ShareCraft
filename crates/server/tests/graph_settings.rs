//! The administrator's Microsoft 365 settings: tenants (an app and its client secret) and the
//! SharePoint libraries approved for connection. The fake Graph stands in for Microsoft; every id
//! and secret here is made up, and no secret may ever show in an answer or an event.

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

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode as HttpStatus;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use collab_core::ids::NodeId;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Config, FakeGraph};
use records::{NewSource, SecretId, SourceKind, SourceMode, SourceState};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::graph::GraphBases;
use server::secret_provider::SecretProviderSettings;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const PROVIDER_TOKEN: &str = "provider-token-for-tests-77";
const OTHER_SECRET: &str = "not-the-real-secret-91";

/// A secret provider that keeps values in memory, and can be told to be down.
struct Provider {
    values: Arc<Mutex<HashMap<String, String>>>,
    down: Arc<Mutex<bool>>,
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
struct ProviderState {
    values: Arc<Mutex<HashMap<String, String>>>,
    down: Arc<Mutex<bool>>,
}

async fn provider_put(
    State(s): State<ProviderState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    if *s.down.lock().unwrap() {
        return HttpStatus::SERVICE_UNAVAILABLE.into_response();
    }
    let Ok(json) = serde_json::from_slice::<Value>(&body) else {
        return HttpStatus::BAD_REQUEST.into_response();
    };
    let value = json["value"].as_str().unwrap_or_default().to_owned();
    s.values.lock().unwrap().insert(name, value);
    HttpStatus::NO_CONTENT.into_response()
}

async fn provider_get(State(s): State<ProviderState>, Path(name): Path<String>) -> Response {
    if *s.down.lock().unwrap() {
        return HttpStatus::SERVICE_UNAVAILABLE.into_response();
    }
    match s.values.lock().unwrap().get(&name) {
        Some(value) => axum::Json(json!({ "value": value })).into_response(),
        None => HttpStatus::NOT_FOUND.into_response(),
    }
}

async fn provider_delete(State(s): State<ProviderState>, Path(name): Path<String>) -> Response {
    if *s.down.lock().unwrap() {
        return HttpStatus::SERVICE_UNAVAILABLE.into_response();
    }
    s.values.lock().unwrap().remove(&name);
    HttpStatus::NO_CONTENT.into_response()
}

impl Provider {
    async fn start() -> Provider {
        let state = ProviderState {
            values: Arc::default(),
            down: Arc::default(),
        };
        let app = Router::new()
            .route(
                "/v1/secrets/{name}",
                get(provider_get).put(provider_put).delete(provider_delete),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Provider {
            values: state.values,
            down: state.down,
            addr,
            task,
        }
    }

    fn settings(&self) -> SecretProviderSettings {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("provider.token");
        std::fs::write(&file, format!("{PROVIDER_TOKEN}\n")).unwrap();
        SecretProviderSettings::from_values(
            Some(&format!("http://{}", self.addr)),
            Some(file.to_str().unwrap()),
        )
        .unwrap()
        .expect("settings")
    }

    fn set_down(&self, down: bool) {
        *self.down.lock().unwrap() = down;
    }

    fn held(&self) -> usize {
        self.values.lock().unwrap().len()
    }
}

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    someone: TestUser,
    /// Every answer's text, to prove no secret is among them.
    seen: Mutex<Vec<String>>,
    secret: String,
}

impl Env {
    async fn new() -> Env {
        Env::with_provider(None).await
    }

    async fn with_provider(provider: Option<SecretProviderSettings>) -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
            config.secret_provider = provider;
        })
        .await;
        let admin = server.admin("Graph admin").await;
        let someone = server.user("Graph member").await;
        Env {
            server,
            fake,
            admin,
            someone,
            seen: Mutex::new(Vec::new()),
            secret: Config::default().secret,
        }
    }

    async fn call(
        &self,
        user: &TestUser,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .server
            .http(Some(user))
            .request(method, self.server.url(path));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        self.seen.lock().unwrap().push(text.clone());
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    fn tenant_body(&self, secret: Option<&str>) -> Value {
        let config = self.fake.config();
        let mut body = json!({
            "name": "Fake Org",
            "address": "fake.sharepoint.com",
            "client_id": config.client_id,
        });
        if let Some(secret) = secret {
            body["client_secret"] = json!(secret);
        }
        body
    }

    async fn put_tenant(&self, id: Uuid, body: Value) -> (StatusCode, Value) {
        self.call(
            &self.admin,
            Method::PUT,
            &format!("/api/settings/microsoft365/tenants/{id}"),
            Some(body),
        )
        .await
    }

    /// A tenant with the right secret.
    async fn good_tenant(&self) -> Uuid {
        let id = Uuid::new_v4();
        let (status, answer) = self
            .put_tenant(id, self.tenant_body(Some(&self.secret)))
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        id
    }

    /// A library on the fake, its address, and its drive id.
    fn library(&self) -> (String, String) {
        let drive = self.fake.add_drive("team", "Documents").unwrap();
        (
            "https://fake.sharepoint.com/sites/team/Documents".to_owned(),
            drive,
        )
    }

    async fn approve(&self, tenant: Uuid, address: &str) -> (StatusCode, Value) {
        self.call(
            &self.admin,
            Method::POST,
            "/api/settings/microsoft365/libraries",
            Some(json!({ "tenant": tenant, "address": address })),
        )
        .await
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(self.server.records_db().test_pool())
            .await
            .unwrap()
    }

    async fn events(&self) -> Vec<(String, Value)> {
        let rows: Vec<(String, Value)> =
            sqlx::query_as("select kind, detail from events where kind like 'graph_%' order by id")
                .fetch_all(self.server.records_db().test_pool())
                .await
                .unwrap();
        rows
    }

    fn nothing_leaked(&self, secrets: &[&str]) {
        for text in self.seen.lock().unwrap().iter() {
            for secret in secrets {
                assert!(
                    !text.contains(secret),
                    "a secret showed in an answer: {text}"
                );
            }
        }
    }
}

#[tokio::test]
async fn non_admin_is_refused() {
    let env = Env::new().await;
    let id = Uuid::new_v4();
    let routes = [
        (Method::GET, "/api/settings/microsoft365".to_owned(), None),
        (
            Method::PUT,
            format!("/api/settings/microsoft365/tenants/{id}"),
            Some(env.tenant_body(Some(&env.secret))),
        ),
        (
            Method::DELETE,
            format!("/api/settings/microsoft365/tenants/{id}"),
            None,
        ),
        (
            Method::POST,
            "/api/settings/microsoft365/libraries".to_owned(),
            Some(
                json!({ "tenant": id, "address": "https://fake.sharepoint.com/sites/team/Documents" }),
            ),
        ),
        (
            Method::DELETE,
            format!("/api/settings/microsoft365/libraries/{id}"),
            None,
        ),
        (
            Method::POST,
            format!("/api/settings/microsoft365/libraries/{id}/check"),
            None,
        ),
    ];
    for (method, path, body) in routes {
        let (status, answer) = env
            .call(&env.someone, method.clone(), &path, body.clone())
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {answer}");
    }
    assert_eq!(env.count("select count(*) from graph_tenants").await, 0);
    assert!(env.fake.log().is_empty(), "nothing reached Microsoft");
}

#[tokio::test]
async fn bad_secret_stores_nothing() {
    let env = Env::new().await;
    let secrets = env.count("select count(*) from secrets").await;
    let (status, answer) = env
        .put_tenant(Uuid::new_v4(), env.tenant_body(Some(OTHER_SECRET)))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "tenant_sign_in_failed");
    assert!(answer["message"].as_str().is_some_and(|m| !m.is_empty()));
    assert_eq!(env.count("select count(*) from graph_tenants").await, 0);
    assert_eq!(env.count("select count(*) from secrets").await, secrets);
    assert!(
        env.events().await.is_empty(),
        "a refused change is no change"
    );
    env.nothing_leaked(&[OTHER_SECRET]);

    // An address that is not SharePoint is explained, and stores nothing either.
    let mut body = env.tenant_body(Some(&env.secret));
    body["address"] = json!("example.com");
    let (status, answer) = env.put_tenant(Uuid::new_v4(), body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "tenant_sign_in_failed");
    assert_eq!(env.count("select count(*) from graph_tenants").await, 0);
    assert_eq!(env.count("select count(*) from secrets").await, secrets);

    // A new tenant needs its secret.
    let (status, answer) = env.put_tenant(Uuid::new_v4(), env.tenant_body(None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(env.count("select count(*) from graph_tenants").await, 0);
}

#[tokio::test]
async fn good_secret_is_stored_through_secret_store_only() {
    let provider = Provider::start().await;
    let env = Env::with_provider(Some(provider.settings())).await;
    let id = env.good_tenant().await;

    // The value went to the provider, and the database holds an id and no ciphertext.
    assert_eq!(provider.held(), 1);
    assert!(
        provider
            .values
            .lock()
            .unwrap()
            .values()
            .all(|stored| !stored.is_empty())
    );
    let secret: Uuid = sqlx::query_scalar("select secret from graph_tenants where id = $1")
        .bind(id)
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap();
    assert!(matches!(
        env.server
            .records_db()
            .get_stored_secret(SecretId(secret))
            .await
            .unwrap(),
        Some(records::StoredSecret::External)
    ));

    // The stored secret opens under the tenant's context, and signs in.
    let state = env.server.app_state().await;
    let graph = state.graphs().for_tenant(&state, id).await.unwrap();
    let (_, drive) = env.library();
    assert!(graph.root(&drive).await.is_ok());

    // The tenant as read back: the host, directory id and app, a secret that is set.
    let (status, answer) = env
        .call(&env.admin, Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let tenant = &answer["tenants"][0];
    assert_eq!(tenant["id"], json!(id));
    assert_eq!(tenant["name"], "Fake Org");
    assert_eq!(tenant["host"], "fake.sharepoint.com");
    assert_eq!(tenant["tenant_id"], json!(env.fake.config().tenant_id));
    assert_eq!(tenant["client_id"], json!(env.fake.config().client_id));
    assert_eq!(tenant["secret_set"], true);
    assert_eq!(tenant["libraries_using"], 0);
    env.nothing_leaked(&[&env.secret]);
}

#[tokio::test]
async fn secret_never_in_answer_or_event() {
    let env = Env::new().await;
    let id = env.good_tenant().await;
    let (_, drive) = env.library();
    let address = "https://fake.sharepoint.com/sites/team/Documents";
    let (status, approved) = env.approve(id, address).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let _ = drive;
    // Replace the secret with the same value, then read, check and remove everything.
    let (status, _) = env.put_tenant(id, env.tenant_body(Some(&env.secret))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, listing) = env
        .call(&env.admin, Method::GET, "/api/settings/microsoft365", None)
        .await;
    let library = listing["libraries"][0]["id"].as_str().unwrap().to_owned();
    let (status, _) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/settings/microsoft365/libraries/{library}/check"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/settings/microsoft365/libraries/{library}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/settings/microsoft365/tenants/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    env.nothing_leaked(&[&env.secret]);

    // Every change is an event: who did it and the name, never a value.
    let events = env.events().await;
    let kinds: Vec<&str> = events.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "graph_tenant.saved",
            "graph_library.approved",
            "graph_tenant.saved",
            "graph_library.withdrawn",
            "graph_tenant.removed",
        ]
    );
    for (_, detail) in &events {
        let text = detail.to_string();
        assert!(!text.contains(&env.secret), "{text}");
        assert!(
            !text.contains("secret") && !text.contains("token"),
            "{text}"
        );
    }
    assert_eq!(events[0].1["tenant"], "Fake Org");
    assert_eq!(events[1].1["library"], "Documents");
    let actors: Vec<Option<Uuid>> =
        sqlx::query_scalar("select actor from events where kind like 'graph_%' order by id")
            .fetch_all(env.server.records_db().test_pool())
            .await
            .unwrap();
    assert!(
        actors.iter().all(|a| *a == Some(env.admin.id.0)),
        "{actors:?}"
    );
    // And nothing in the database, beyond the sealed secret row, holds the value in the clear.
    let leaked: i64 = sqlx::query_scalar("select count(*) from events where detail::text like $1")
        .bind(format!("%{}%", env.secret))
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap();
    assert_eq!(leaked, 0);
}

#[tokio::test]
async fn replacing_secret_forgets_old() {
    let env = Env::new().await;
    let id = env.good_tenant().await;
    let old: Uuid = sqlx::query_scalar("select secret from graph_tenants where id = $1")
        .bind(id)
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap();

    // A replacement that does not sign in changes nothing: the old secret stays.
    let (status, answer) = env
        .put_tenant(id, env.tenant_body(Some(OTHER_SECRET)))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    let now: Uuid = sqlx::query_scalar("select secret from graph_tenants where id = $1")
        .bind(id)
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap();
    assert_eq!(now, old);
    assert_eq!(env.count("select count(*) from secrets").await, 1);

    // The name changes with no new secret: the same secret stays in use.
    let mut body = env.tenant_body(None);
    body["name"] = json!("Renamed Org");
    let (status, answer) = env.put_tenant(id, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["name"], "Renamed Org");
    let same: Uuid = sqlx::query_scalar("select secret from graph_tenants where id = $1")
        .bind(id)
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap();
    assert_eq!(same, old);

    // A good replacement: a new secret row, and the old one is gone.
    let state = env.server.app_state().await;
    let before = state.graphs().for_tenant(&state, id).await.unwrap();
    let (status, answer) = env.put_tenant(id, env.tenant_body(Some(&env.secret))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let new: Uuid = sqlx::query_scalar("select secret from graph_tenants where id = $1")
        .bind(id)
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap();
    assert_ne!(new, old);
    let old_rows: i64 = sqlx::query_scalar("select count(*) from secrets where id = $1")
        .bind(old)
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap();
    assert_eq!(old_rows, 0, "the old secret is forgotten");
    assert_eq!(env.count("select count(*) from secrets").await, 1);
    // The client built with the old secret was dropped: the next use builds a new one.
    let after = state.graphs().for_tenant(&state, id).await.unwrap();
    assert!(!Arc::ptr_eq(&before, &after));
    env.nothing_leaked(&[&env.secret, OTHER_SECRET]);
}

#[tokio::test]
async fn ungranted_library_is_explained() {
    let env = Env::new().await;
    let tenant = env.good_tenant().await;
    let (address, _) = env.library();
    env.fake.revoke("team");
    let (status, answer) = env.approve(tenant, &address).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "library_not_granted");
    assert_eq!(answer["client_id"], json!(env.fake.config().client_id));
    assert!(
        answer["site_id"]
            .as_str()
            .is_some_and(|s| s.contains("team")),
        "{answer}"
    );
    assert!(answer["message"].as_str().is_some_and(|m| !m.is_empty()));
    assert_eq!(env.count("select count(*) from graph_libraries").await, 0);

    // Once the site is granted, the same request is approved.
    env.fake.grant("team");
    let (status, answer) = env.approve(tenant, &address).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["name"], "Documents");
    assert_eq!(env.count("select count(*) from graph_libraries").await, 1);
    let approved = answer["id"].clone();
    // The same library twice is refused, naming the approval that has it.
    let (status, answer) = env.approve(tenant, &address).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "library_already_approved");
    assert_eq!(answer["approval"], approved);

    // The check says so when the grant is taken away.
    env.fake.revoke("team");
    let approval = answer_id(&env, 0).await;
    let (status, found) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/settings/microsoft365/libraries/{approval}/check"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["ok"], false);
    assert_eq!(found["reason"], "not_granted");
    assert!(found["message"].as_str().is_some_and(|m| !m.is_empty()));
    env.fake.grant("team");
    let (_, found) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/settings/microsoft365/libraries/{approval}/check"),
            None,
        )
        .await;
    assert_eq!(found["ok"], true, "{found}");
}

#[tokio::test]
async fn approved_names_are_open_to_members_and_say_no_more() {
    let env = Env::new().await;
    let tenant = env.good_tenant().await;
    let (address, _) = env.library();
    let (status, answer) = env.approve(tenant, &address).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, names) = env
        .call(&env.someone, Method::GET, "/api/sharepoint/libraries", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{names}");
    let list = names.as_array().expect("a list");
    assert_eq!(list.len(), 1, "{names}");
    assert_eq!(list[0]["name"], "Documents");
    assert_eq!(list[0]["site"], "team");
    assert!(list[0]["id"].is_string());
    // Only the id, name and site: no address, host, tenant or client id.
    assert_eq!(list[0].as_object().map(serde_json::Map::len), Some(3));
}

async fn answer_id(env: &Env, at: usize) -> String {
    let (_, listing) = env
        .call(&env.admin, Method::GET, "/api/settings/microsoft365", None)
        .await;
    listing["libraries"][at]["id"].as_str().unwrap().to_owned()
}

fn read_only(library: NodeId, by: collab_core::ids::UserId) -> NewSource {
    NewSource {
        library,
        kind: SourceKind::SharePoint,
        owner: String::new(),
        repo: String::new(),
        branch: String::new(),
        folder: String::new(),
        location: None,
        mode: SourceMode::ReadOnly,
        token: None,
        poll_seconds: 300,
        connected_by: by,
    }
}

#[tokio::test]
async fn withdrawing_stops_libraries() {
    let env = Env::new().await;
    let tenant = env.good_tenant().await;
    let (address, _) = env.library();
    let (status, library) = env.approve(tenant, &address).await;
    assert_eq!(status, StatusCode::OK, "{library}");
    let approval: Uuid = library["id"].as_str().unwrap().parse().unwrap();

    // A ShareCraft library connected through the approval.
    let node = common::Site::library(&env.server).await;
    env.server
        .records_db()
        .connect_graph_source(
            &read_only(node, env.admin.id),
            &records::NewGraphState {
                approval,
                folder_id: None,
                show_restricted: false,
            },
        )
        .await
        .unwrap();
    let (_, listing) = env
        .call(&env.admin, Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert_eq!(
        listing["libraries"][0]["connected"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(listing["tenants"][0]["libraries_using"], 1);

    let (status, answer) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/settings/microsoft365/libraries/{approval}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["stopped"], 1);

    let (_, status) = env
        .server
        .records_db()
        .source_of(node)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.state, SourceState::NotConnected);
    assert_eq!(
        status.last_error.as_deref(),
        Some("This SharePoint library is no longer approved for ShareCraft.")
    );
    let (_, listing) = env
        .call(&env.admin, Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert!(listing["libraries"].as_array().unwrap().is_empty());
    // Withdrawing again says it is not there.
    let (status, _) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/settings/microsoft365/libraries/{approval}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn tenant_in_use_cannot_be_removed() {
    let env = Env::new().await;
    let tenant = env.good_tenant().await;
    let (address, _) = env.library();
    let (_, library) = env.approve(tenant, &address).await;
    let approval = library["id"].as_str().unwrap().to_owned();
    let path = format!("/api/settings/microsoft365/tenants/{tenant}");
    let (status, answer) = env.call(&env.admin, Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "tenant_in_use");
    assert_eq!(env.count("select count(*) from graph_tenants").await, 1);
    assert_eq!(env.count("select count(*) from secrets").await, 1);

    let (status, _) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/settings/microsoft365/libraries/{approval}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, answer) = env.call(&env.admin, Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(env.count("select count(*) from graph_tenants").await, 0);
    assert_eq!(
        env.count("select count(*) from secrets").await,
        0,
        "its secret is forgotten"
    );
    let (status, _) = env.call(&env.admin, Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn provider_down_answers_503() {
    let provider = Provider::start().await;
    let env = Env::with_provider(Some(provider.settings())).await;
    provider.set_down(true);
    let (status, answer) = env
        .put_tenant(Uuid::new_v4(), env.tenant_body(Some(&env.secret)))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
    assert_eq!(answer["error"], "secret_store_unavailable");
    assert_eq!(env.count("select count(*) from graph_tenants").await, 0);
    assert_eq!(provider.held(), 0);
    env.nothing_leaked(&[&env.secret]);

    // Back up: the same request works.
    provider.set_down(false);
    let (status, answer) = env
        .put_tenant(Uuid::new_v4(), env.tenant_body(Some(&env.secret)))
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

#[tokio::test]
async fn secret_expiry_is_flagged() {
    let env = Env::new().await;
    let today = OffsetDateTime::now_utc().date();
    let cases = [
        (today + Duration::days(200), "ok"),
        (today + Duration::days(10), "expires_soon"),
        (today - Duration::days(1), "expired"),
    ];
    for (date, expected) in cases {
        let mut body = env.tenant_body(Some(&env.secret));
        body["secret_expires"] = json!(date.to_string());
        let id = Uuid::new_v4();
        let (status, answer) = env.put_tenant(id, body).await;
        // One host, one tenant: the later ones replace the first.
        let _ = id;
        assert!(
            status == StatusCode::OK || status == StatusCode::CONFLICT,
            "{answer}"
        );
        if status == StatusCode::CONFLICT {
            continue;
        }
        assert_eq!(answer["secret_status"], expected, "{answer}");
        assert_eq!(
            answer["secret_warning"].is_string(),
            expected != "ok",
            "{answer}"
        );
        let (_, _) = env
            .call(
                &env.admin,
                Method::DELETE,
                &format!("/api/settings/microsoft365/tenants/{id}"),
                None,
            )
            .await;
    }
    // A date that is not a date is refused.
    let mut body = env.tenant_body(Some(&env.secret));
    body["secret_expires"] = json!("soon");
    let (status, _) = env.put_tenant(Uuid::new_v4(), body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn the_overview_names_secrets_that_run_out() {
    let env = Env::new().await;
    let (_, overview) = env
        .call(&env.admin, Method::GET, "/api/admin/overview", None)
        .await;
    assert_eq!(overview["secrets"], json!([]), "{overview}");
    assert_eq!(overview["microsoft365_connections"], 0, "{overview}");
    let soon = OffsetDateTime::now_utc().date() + Duration::days(10);
    let mut body = env.tenant_body(Some(&env.secret));
    body["secret_expires"] = json!(soon.to_string());
    let (status, answer) = env.put_tenant(Uuid::new_v4(), body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (_, overview) = env
        .call(&env.admin, Method::GET, "/api/admin/overview", None)
        .await;
    assert_eq!(
        overview["secrets"],
        json!([{ "name": answer["name"], "expires": soon.to_string(), "status": "expires_soon" }]),
        "{overview}"
    );
}
