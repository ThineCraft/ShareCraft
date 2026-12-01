//! Setting up a Microsoft 365 connection with one administrator sign-in, through the routes, with
//! the fake Graph standing in for Microsoft. Every id, code and secret here is made up, and no
//! token, code or secret may ever show in an answer, an event or the log.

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
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode as HttpStatus;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Admin, Config, DirStep, FakeGraph, Lag, LagOf, Role};
use records::{NewSigninRun, SetUpBy, SigninPurpose};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::config::SetupClientSetting;
use server::graph::{GraphBases, secret_context};
use server::graph_signin::SigninTiming;
use server::secret_provider::SecretProviderSettings;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

const ADDRESS: &str = "fake.sharepoint.com";
const LIBRARY: &str = "https://fake.sharepoint.com/sites/team/Documents";
const SETUP_CLIENT: &str = "3a5b1c2d-0000-4000-8000-1234567890ab";
const PROVIDER_TOKEN: &str = "provider-token-for-tests-77";
/// Set, to a directory, in the child process [`no_secret_token_or_code_in_any_answer_event_or_log`]
/// starts: [`signin_leak_scenario`] then writes what it saw there.
const INNER: &str = "SHARECRAFT_GRAPH_SETUP_LEAK_SCENARIO";
const DONE: &str = "sign-in leak scenario finished";

const APP_ROLES: &str = "That needs a Global Administrator, a Cloud Application Administrator or an Application Administrator.";
const SLOW_DOWN: &str =
    "Microsoft asked ShareCraft to slow down. Choose Continue setup in a minute.";
const WAITING: &str = "Waiting for you to sign in to Microsoft in the other tab.";
const EXPIRED_LINK: &str = "This sign-in link has expired. Start again in ShareCraft.";
const SECURITY_DEFAULTS: &str = "Your organisation's security defaults block this sign-in. Sign in with an account that has MFA set up, or set ShareCraft up by hand below.";
const PENDING: &str =
    "Set up. Microsoft has not yet accepted the new secret. Choose Check again in a few minutes.";
const NOT_ACCEPTED: &str = "Microsoft has not accepted the secret yet. Try again in a few minutes.";

/// Waits and bounds short enough for a test.
fn quick() -> SigninTiming {
    SigninTiming {
        wait_check: Duration::from_millis(30),
        object_waits: vec![Duration::from_millis(20); 100],
        object_bound: Duration::from_millis(400),
        secret_waits: vec![Duration::from_millis(20)],
        secret_bound: Duration::from_millis(400),
        grant_waits: vec![Duration::from_millis(20)],
        grant_bound: Duration::from_millis(400),
        ..SigninTiming::default()
    }
}

/// A secret provider that keeps values in memory, and can be told to be down.
struct Provider {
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
}

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    someone: TestUser,
    /// Every answer's text but the start answers', which carry the state and the nonce once.
    seen: Mutex<Vec<String>>,
    /// The start answers' text.
    starts: Mutex<Vec<String>>,
    /// The states and authorization codes of the sign-ins followed.
    codes: Mutex<Vec<String>>,
}

impl Env {
    async fn new() -> Env {
        Env::build(None, true).await
    }

    async fn build(provider: Option<SecretProviderSettings>, setup_client: bool) -> Env {
        let setting = if setup_client {
            SetupClientSetting::Fixed(SETUP_CLIENT.to_owned())
        } else {
            SetupClientSetting::Off
        };
        Env::build_setting(provider, setting).await
    }

    async fn build_setting(
        provider: Option<SecretProviderSettings>,
        setting: SetupClientSetting,
    ) -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
            config.secret_provider = provider;
            config.graph_setup_client = setting;
        })
        .await;
        let admin = server.admin("Graph admin").await;
        let someone = server.user("Graph member").await;
        server
            .app_state()
            .await
            .graphs()
            .set_signin_timing_for_tests(quick());
        Env {
            server,
            fake,
            admin,
            someone,
            seen: Mutex::new(Vec::new()),
            starts: Mutex::new(Vec::new()),
            codes: Mutex::new(Vec::new()),
        }
    }

    async fn set_timing(&self, timing: SigninTiming) {
        self.server
            .app_state()
            .await
            .graphs()
            .set_signin_timing_for_tests(timing);
    }

    async fn call_as(
        &self,
        user: &TestUser,
        method: Method,
        path: &str,
        body: Option<Value>,
        keep: bool,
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
        if keep {
            self.seen.lock().unwrap().push(text.clone());
        } else {
            self.starts.lock().unwrap().push(text.clone());
        }
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.call_as(&self.admin, method, path, body, true).await
    }

    /// `POST /signins`, with this server's origin unless the body names one.
    async fn start(&self, mut body: Value) -> (StatusCode, Value) {
        if let Value::Object(map) = &mut body {
            map.entry("origin")
                .or_insert_with(|| json!(self.server.origin()));
        }
        self.call_as(
            &self.admin,
            Method::POST,
            "/api/settings/microsoft365/signins",
            Some(body),
            false,
        )
        .await
    }

    /// Opens a start answer's `authorize_url` at the fake, which answers at once with a `302`
    /// back to ShareCraft; answers where it sends the browser.
    async fn authorize(&self, answer: &Value) -> String {
        let url = answer["authorize_url"].as_str().expect("an authorize_url");
        let browser = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let response = browser.get(url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND, "{url}");
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        let back = reqwest::Url::parse(&location).unwrap();
        for (name, value) in back.query_pairs() {
            if name == "code" || name == "state" {
                self.codes.lock().unwrap().push(value.into_owned());
            }
        }
        location
    }

    /// Follows Microsoft's redirect back to ShareCraft as a browser does: a top-level `GET` with
    /// `user`'s cookie (or none) and no `Origin`. Answers the status, the headers and the page.
    async fn callback(
        &self,
        user: Option<&TestUser>,
        location: &str,
    ) -> (StatusCode, reqwest::header::HeaderMap, String) {
        let mut request = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
            .get(location);
        if let Some(user) = user {
            request = request.header("Cookie", &user.cookie);
        }
        let response = request.send().await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let page = response.text().await.unwrap();
        self.seen.lock().unwrap().push(page.clone());
        (status, headers, page)
    }

    async fn status(&self, run: &str) -> (StatusCode, Value) {
        self.call(
            Method::GET,
            &format!("/api/settings/microsoft365/signins/{run}"),
            None,
        )
        .await
    }

    async fn cancel(&self, run: &str) -> (StatusCode, Value) {
        self.call(
            Method::DELETE,
            &format!("/api/settings/microsoft365/signins/{run}"),
            None,
        )
        .await
    }

    async fn check(&self, tenant: Uuid) -> (StatusCode, Value) {
        self.call(
            Method::POST,
            &format!("/api/settings/microsoft365/tenants/{tenant}/check"),
            None,
        )
        .await
    }

    fn body(&self) -> Value {
        json!({
            "purpose": "setup",
            "address": ADDRESS,
            "name": "Fake Org",
            "origin": self.server.origin(),
        })
    }

    fn person(&self, roles: Vec<Role>) -> Admin {
        Admin {
            tid: self.fake.config().tenant_id,
            name: "admin@fake.onmicrosoft.com".to_owned(),
            roles,
            sites: vec!["*".to_owned()],
        }
    }

    /// Signs the administrator in through a start answer's `authorize_url` and follows the
    /// redirect back with the administrator's cookie.
    async fn approve(&self, answer: &Value) {
        self.approve_as(answer, self.person(vec![Role::GlobalAdmin]))
            .await;
    }

    /// As [`Env::approve`], with `who` signing in at Microsoft.
    async fn approve_as(&self, answer: &Value, who: Admin) {
        self.fake.set_authorize_admin(who);
        let location = self.authorize(answer).await;
        let (status, _, page) = self.callback(Some(&self.admin), &location).await;
        assert_eq!(status, StatusCode::OK, "{page}");
    }

    /// The run's status once it is neither waiting nor working.
    async fn wait_until_finished(&self, run: &str) -> Value {
        let started = Instant::now();
        loop {
            let (status, answer) = self.status(run).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let state = answer["state"].as_str().unwrap();
            if state != "waiting" && state != "working" {
                return answer;
            }
            assert!(
                started.elapsed() < Duration::from_secs(40),
                "the run did not finish: {answer}"
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    /// Starts a run, signs in, and answers the finished run's status.
    async fn run(&self, body: Value) -> Value {
        let (status, answer) = self.start(body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
        self.approve(&answer).await;
        self.wait_until_finished(answer["run"].as_str().unwrap())
            .await
    }

    async fn setup(&self) -> Value {
        self.run(self.body()).await
    }

    async fn continue_run(&self, earlier: &Value) -> Value {
        self.run(json!({ "purpose": "setup", "continue": earlier["run"] }))
            .await
    }

    async fn events(&self) -> Vec<(String, Value)> {
        sqlx::query_as("select kind, detail from events where kind like 'graph_%' order by id")
            .fetch_all(self.server.records_db().test_pool())
            .await
            .unwrap()
    }

    async fn kinds(&self) -> Vec<String> {
        self.events()
            .await
            .into_iter()
            .map(|(kind, _)| kind)
            .collect()
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(self.server.records_db().test_pool())
            .await
            .unwrap()
    }

    /// The apps ShareCraft made (those with a unique name).
    fn made_apps(&self) -> Vec<fake_graph::FakeApp> {
        self.fake
            .apps()
            .into_iter()
            .filter(|app| app.unique_name.is_some())
            .collect()
    }

    /// The directory and site calls the fake has seen.
    fn directory_calls(&self) -> usize {
        self.fake
            .log()
            .iter()
            .filter(|entry| entry.path.contains("/v1.0/"))
            .count()
    }

    async fn tenant(&self, id: &str) -> Option<records::GraphTenant> {
        self.server
            .records_db()
            .graph_tenant(id.parse().unwrap())
            .await
            .unwrap()
    }
}

/// The index of the first entry from `from` that `is` accepts.
fn first_after(
    log: &[fake_graph::LogEntry],
    from: usize,
    is: impl Fn(&str, &str) -> bool,
) -> usize {
    let found = log
        .iter()
        .enumerate()
        .skip(from)
        .find(|(_, entry)| is(&entry.method, &entry.path))
        .map(|(at, _)| at);
    found.unwrap_or_else(|| panic!("no such request after {from}: {log:?}"))
}

/// `text` as the callback page writes it.
fn html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[tokio::test]
async fn setup_end_to_end() {
    let env = Env::new().await;
    let run = env.setup().await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(
        run["message"],
        "Connected to Fake Org. ShareCraft signed in as its own app. Approve a library next."
    );
    assert_eq!(run["can_continue"], false);
    assert_eq!(run["outcome"], "complete");
    assert_eq!(run["library_approved"], false);
    assert!(
        run["steps"]
            .as_array()
            .unwrap()
            .iter()
            .all(|step| step["state"] == "done"),
        "{run}"
    );
    assert_eq!(run["check_pending"], false);

    // The calls happened in the order of the design.
    let log = env.fake.log();
    let graph = first_after(&log, 0, |m, p| {
        m == "GET" && p.contains("servicePrincipals") && p.contains("00000003-0000-0000-c000")
    });
    let upsert = first_after(&log, graph, |m, p| m == "PATCH" && p.contains("uniqueName"));
    let principal = first_after(&log, upsert, |m, p| {
        m == "POST" && p.ends_with("/servicePrincipals")
    });
    let consent = first_after(&log, principal, |m, p| {
        m == "POST" && p.contains("appRoleAssignedTo")
    });
    first_after(&log, consent, |m, p| {
        m == "POST" && p.contains("addPassword")
    });

    // The connection.
    let id = run["connection"].as_str().unwrap();
    let tenant = env.tenant(id).await.expect("the connection is saved");
    let apps = env.made_apps();
    assert_eq!(apps.len(), 1);
    let app = &apps[0];
    assert_eq!(tenant.set_up_by, SetUpBy::Signin);
    assert_eq!(
        tenant.app_object_id.as_deref(),
        Some(app.object_id.as_str())
    );
    assert!(tenant.app_sp_id.is_some());
    assert_eq!(app.passwords.len(), 1);
    assert_eq!(
        tenant.secret_key_id.as_deref(),
        Some(app.passwords[0].0.as_str())
    );
    assert_eq!(tenant.client_id, app.app_id);
    assert_eq!(tenant.tenant_id, env.fake.config().tenant_id);
    let ends = Date::parse(
        &app.passwords[0].2[..10],
        &time::format_description::well_known::Iso8601::DATE,
    )
    .unwrap();
    assert_eq!(tenant.secret_expires, Some(ends));
    assert!(!tenant.check_pending);
    assert!(app.sites_selected);
    assert!(app.single_tenant);

    // The secret opens, and is the one Microsoft made.
    let state = env.server.app_state().await;
    let kept = state
        .secret_store()
        .get(state.db(), tenant.secret, &secret_context(tenant.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        String::from_utf8(kept).unwrap(),
        env.fake.secrets_issued()[0]
    );

    // One sign-in, with no offline_access.
    let asked: Vec<String> = env
        .fake
        .authorize_requests()
        .into_iter()
        .map(|asked| asked.scope)
        .collect();
    assert_eq!(asked.len(), 1);
    assert!(!asked[0].contains("offline_access"), "{asked:?}");
    assert!(asked[0].contains("Application.ReadWrite.All"));
    assert!(!asked[0].contains("Sites.FullControl.All"));

    assert_eq!(
        env.kinds().await,
        [
            "graph_signin.started",
            "graph_signin.signed_in",
            "graph_setup.app_made",
            "graph_setup.consented",
            "graph_tenant.saved",
            "graph_setup.completed",
        ]
    );
}

#[tokio::test]
async fn setup_run_twice_is_refused_before_any_call() {
    let env = Env::new().await;
    assert_eq!(env.setup().await["state"], "done");
    let calls = env.fake.log().len();
    let (status, answer) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "tenant_exists");
    assert_eq!(
        answer["message"],
        "fake.sharepoint.com is already connected. Use Renew secret, or remove the connection first."
    );
    assert_eq!(env.fake.log().len(), calls);
}

#[tokio::test]
async fn failure_then_continue_makes_one_app() {
    for (step, roles) in [
        (
            DirStep::GraphSp,
            "This needs the Privileged Role Administrator or Global Administrator role.",
        ),
        (DirStep::ServicePrincipal, APP_ROLES),
        (
            DirStep::Assign,
            "That needs a Global Administrator or a Privileged Role Administrator.",
        ),
        (DirStep::AddPassword, APP_ROLES),
    ] {
        let env = Env::new().await;
        env.fake.fail_directory(step, 403, 1);
        let run = env.setup().await;
        assert_eq!(run["state"], "failed", "{step:?}: {run}");
        assert_eq!(run["reason"], "not_administrator", "{step:?}: {run}");
        assert_eq!(run["can_continue"], true, "{step:?}: {run}");
        let message = run["message"].as_str().unwrap();
        assert!(message.contains(roles), "{step:?}: {message}");
        assert!(!message.contains(".."), "{step:?}: {message}");
        assert!(
            message.starts_with("Microsoft 365 did not let this account "),
            "{step:?}: {message}"
        );
        assert!(
            run["steps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["state"] == "failed"),
            "{run}"
        );

        let again = env.continue_run(&run).await;
        assert_eq!(again["state"], "done", "{step:?}: {again}");
        assert_eq!(again["connection"], run["connection"]);
        let apps = env.made_apps();
        assert_eq!(apps.len(), 1, "{step:?}");
        assert_eq!(apps[0].passwords.len(), 1, "{step:?}");
        assert!(
            env.tenant(run["connection"].as_str().unwrap())
                .await
                .is_some()
        );
    }
}

#[tokio::test]
async fn store_down_removes_the_new_secret() {
    let provider = Provider::start().await;
    let env = Env::build(Some(provider.settings()), true).await;
    provider.set_down(true);
    let run = env.setup().await;
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["reason"], "store_unavailable");
    assert_eq!(
        run["message"],
        "The secret store could not be reached, so ShareCraft removed the secret it had just made. Nothing else needs undoing. Try again when the store is back."
    );
    let apps = env.made_apps();
    assert_eq!(apps.len(), 1);
    assert!(apps[0].passwords.is_empty(), "the secret was removed");
    assert_eq!(env.count("select count(*) from graph_tenants").await, 0);
    assert_eq!(run["can_continue"], true);
    // And once the store is back, the run carries on to the end with one secret.
    provider.set_down(false);
    let again = env.continue_run(&run).await;
    assert_eq!(again["state"], "done", "{again}");
    assert_eq!(env.made_apps()[0].passwords.len(), 1);
}

#[tokio::test]
async fn left_secret_is_named_when_removal_fails() {
    let provider = Provider::start().await;
    let env = Env::build(Some(provider.settings()), true).await;
    provider.set_down(true);
    env.fake.fail_directory(DirStep::RemovePassword, 403, 9);
    let run = env.setup().await;
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["reason"], "secret_left");
    let message = run["message"].as_str().unwrap();
    assert!(
        message.contains("A client secret named 'ShareCraft "),
        "{message}"
    );
    assert!(
        message.contains("was left on the app ShareCraft in Microsoft Entra. Delete it there."),
        "{message}"
    );
    let events = env.events().await;
    let (_, left) = events
        .iter()
        .find(|(kind, _)| kind == "graph_setup.secret_left")
        .expect("the event");
    let detail = left.as_object().unwrap();
    assert_eq!(detail.len(), 2, "{left}");
    let name = detail["name"].as_str().unwrap();
    assert!(name.starts_with("ShareCraft "));
    assert!(message.contains(name), "{message}");
    let key = detail["key_id"].as_str().unwrap();
    assert_eq!(env.made_apps()[0].passwords[0].0, key);
}

#[tokio::test]
async fn left_secret_is_named_when_removal_answers_500() {
    let provider = Provider::start().await;
    let env = Env::build(Some(provider.settings()), true).await;
    provider.set_down(true);
    env.fake.fail_directory(DirStep::RemovePassword, 500, 9);
    let run = env.setup().await;
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["reason"], "secret_left");
    assert!(
        run["message"]
            .as_str()
            .unwrap()
            .contains("A client secret named 'ShareCraft "),
        "{run}"
    );
    assert!(
        env.kinds()
            .await
            .contains(&"graph_setup.secret_left".to_owned())
    );
}

#[tokio::test]
async fn a_declined_sign_in_cannot_be_continued() {
    let env = Env::new().await;
    let (_, started) = env.start(env.body()).await;
    env.fake.refuse_authorize(65004, 1);
    let location = env.authorize(&started).await;
    env.callback(Some(&env.admin), &location).await;
    let run = env
        .wait_until_finished(started["run"].as_str().unwrap())
        .await;
    assert_eq!(run["can_continue"], false);
    let (status, answer) = env
        .start(json!({ "purpose": "setup", "continue": run["run"] }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "invalid_request");
}

#[tokio::test]
async fn hand_made_sharecraft_app_is_untouched() {
    let env = Env::new().await;
    let (by_hand, _) = env.fake.add_app_by_hand("ShareCraft");
    let run = env.setup().await;
    assert_eq!(run["state"], "done", "{run}");
    let apps = env.fake.apps();
    assert_eq!(apps.len(), 2);
    let hand = apps.iter().find(|a| a.object_id == by_hand).unwrap();
    assert!(hand.unique_name.is_none());
    assert!(hand.passwords.is_empty());
    assert!(hand.role_ids.is_empty());
    assert!(!hand.sites_selected);
    assert_eq!(hand.display_name, "ShareCraft");
    assert_eq!(env.made_apps().len(), 1);
    assert!(
        run["message"].as_str().unwrap().contains(
            "Your organisation already has another app called ShareCraft. ShareCraft did not change it."
        ),
        "{run}"
    );
}

#[tokio::test]
async fn deleted_app_says_restore_it() {
    let env = Env::new().await;
    env.fake.fail_directory(DirStep::ServicePrincipal, 403, 1);
    let run = env.setup().await;
    assert_eq!(run["state"], "failed", "{run}");
    let object_id = env.made_apps()[0].object_id.clone();
    assert!(env.fake.delete_app(&object_id));
    let again = env.continue_run(&run).await;
    assert_eq!(again["state"], "failed", "{again}");
    assert_eq!(again["reason"], "app_deleted");
    assert_eq!(
        again["message"],
        "The app ShareCraft made earlier is in Microsoft Entra's deleted items. Restore it there, or remove this connection and set up again."
    );
}

#[tokio::test]
async fn connection_saved_meanwhile_removes_the_new_secret() {
    let env = Env::new().await;
    let (status, started) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    // While the code waits, a connection for the same host is saved by hand.
    let config = env.fake.config();
    let other = Uuid::new_v4();
    let (status, saved) = env
        .call(
            Method::PUT,
            &format!("/api/settings/microsoft365/tenants/{other}"),
            Some(json!({
                "name": "By hand",
                "address": ADDRESS,
                "client_id": config.client_id,
                "client_secret": config.secret,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let secrets = env.count("select count(*) from secrets").await;
    env.approve(&started).await;
    let run = env
        .wait_until_finished(started["run"].as_str().unwrap())
        .await;
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["reason"], "connection_not_saved");
    assert_eq!(run["can_continue"], true);
    // Continue is refused for this, so the sentence does not offer it.
    assert!(
        !run["message"].as_str().unwrap().contains("Continue setup"),
        "{run}"
    );
    let apps = env.made_apps();
    assert_eq!(apps.len(), 1);
    assert!(apps[0].passwords.is_empty(), "the new secret was removed");
    assert_eq!(
        env.count("select count(*) from secrets").await,
        secrets,
        "the run's secret is forgotten"
    );
    assert_eq!(env.count("select count(*) from graph_tenants").await, 1);
    // Continuing is refused: that host is connected now.
    let (status, answer) = env
        .start(json!({ "purpose": "setup", "continue": run["run"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "tenant_exists");
}

#[tokio::test]
async fn throttled_step_says_slow_down() {
    let env = Env::new().await;
    env.fake.fail_directory(DirStep::UpsertApp, 429, 1);
    let run = env.setup().await;
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["reason"], "throttled");
    assert_eq!(run["message"], SLOW_DOWN);
    assert_eq!(run["can_continue"], true);
    let again = env.continue_run(&run).await;
    assert_eq!(again["state"], "done", "{again}");
}

#[tokio::test]
async fn setup_with_first_library_grants_and_approves() {
    let env = Env::new().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let mut body = env.body();
    body["library"] = json!(LIBRARY);
    let run = env.run(body).await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(
        run["message"],
        "Connected to Fake Org. ShareCraft signed in as its own app. The library is approved."
    );
    assert_eq!(run["library_approved"], true);
    assert_eq!(run["outcome"], "complete");
    let asked: Vec<String> = env
        .fake
        .authorize_requests()
        .into_iter()
        .map(|asked| asked.scope)
        .collect();
    assert_eq!(asked.len(), 1);
    for scope in [
        "Application.ReadWrite.All",
        "AppRoleAssignment.ReadWrite.All",
        "Sites.FullControl.All",
    ] {
        assert!(asked[0].contains(scope), "{asked:?}");
    }
    assert!(!asked[0].contains("offline_access"));
    let app = &env.made_apps()[0];
    assert!(
        env.fake
            .site_grants("team")
            .contains(&(app.app_id.clone(), "read".to_owned()))
    );
    let (status, answer) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["libraries"].as_array().unwrap().len(), 1, "{answer}");
    let kinds = env.kinds().await;
    let granted = kinds
        .iter()
        .position(|k| k == "graph_site.granted")
        .unwrap();
    let approved = kinds
        .iter()
        .position(|k| k == "graph_library.approved")
        .unwrap();
    assert!(granted < approved, "{kinds:?}");
    assert_eq!(
        run["steps"].as_array().unwrap().len(),
        7,
        "the library has a step: {run}"
    );
}

#[tokio::test]
async fn first_library_waits_for_the_grant_to_take_effect() {
    // Within the bound.
    let env = Env::new().await;
    env.fake.add_drive("team", "Documents").unwrap();
    env.fake.lag(LagOf::SiteGrant, Lag::Requests(2));
    let mut body = env.body();
    body["library"] = json!(LIBRARY);
    let run = env.run(body.clone()).await;
    assert_eq!(run["state"], "done", "{run}");
    assert!(
        run["message"]
            .as_str()
            .unwrap()
            .contains("The library is approved.")
    );
    assert_eq!(run["library_approved"], true);
    assert_eq!(run["outcome"], "complete");
    assert_eq!(env.count("select count(*) from graph_libraries").await, 1);

    // Beyond it: granted, not approved.
    let env = Env::new().await;
    env.fake.add_drive("team", "Documents").unwrap();
    env.fake.lag(LagOf::SiteGrant, Lag::Forever);
    // This server's own origin, not the first one's.
    body["origin"] = json!(env.server.origin());
    let run = env.run(body).await;
    assert_eq!(run["state"], "done", "{run}");
    assert!(
        run["message"].as_str().unwrap().contains(
            "Access is granted, but SharePoint has not let ShareCraft in yet. Choose Check in a few minutes."
        ),
        "{run}"
    );
    assert_eq!(run["library_approved"], false);
    assert_eq!(run["outcome"], "partial");
    assert_eq!(env.count("select count(*) from graph_libraries").await, 0);
}

#[tokio::test]
async fn a_library_that_cannot_be_granted_does_not_fail_the_setup() {
    let env = Env::new().await;
    let mut body = env.body();
    body["library"] = json!("https://fake.sharepoint.com/sites/nowhere/Documents");
    let run = env.run(body).await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["outcome"], "partial");
    assert_eq!(run["library_approved"], false);
    assert_eq!(run["can_continue"], false);
    assert_eq!(
        run["message"],
        "Connected to Fake Org. ShareCraft signed in as its own app. ShareCraft could not approve \
         the library. SharePoint could not find that site. Choose Approve library below. If \
         SharePoint says ShareCraft has no access yet, choose Grant access."
    );
    // The connection is saved and proved, and step 8 ran.
    let tenant = env
        .tenant(run["connection"].as_str().unwrap())
        .await
        .unwrap();
    assert!(!tenant.check_pending);
    assert_eq!(run["check_pending"], false);
    assert_eq!(env.count("select count(*) from graph_libraries").await, 0);
    assert!(
        run["steps"]
            .as_array()
            .unwrap()
            .iter()
            .all(|step| step["state"] == "done"),
        "{run}"
    );

    // Not a member of the site: the same.
    let env = Env::new().await;
    env.fake.add_drive("team", "Documents").unwrap();
    env.fake.fail_directory(DirStep::GrantSite, 403, 1);
    let mut body = env.body();
    body["library"] = json!(LIBRARY);
    let run = env.run(body).await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["outcome"], "partial");
    assert_eq!(run["library_approved"], false);
    assert_eq!(
        run["message"],
        "Connected to Fake Org. ShareCraft signed in as its own app. ShareCraft could not approve \
         the library. Microsoft 365 did not let this account grant access to the site. That \
         needs a SharePoint Administrator who is also a member of the site. Choose Approve \
         library below. If SharePoint says ShareCraft has no access yet, choose Grant access."
    );
    let tenant = env
        .tenant(run["connection"].as_str().unwrap())
        .await
        .unwrap();
    assert!(!tenant.check_pending);
    assert_eq!(env.count("select count(*) from graph_libraries").await, 0);
}

#[tokio::test]
async fn object_lag_within_and_beyond_bound() {
    let env = Env::new().await;
    env.fake.lag(LagOf::NewObjects, Lag::Requests(3));
    let run = env.setup().await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(env.made_apps().len(), 1);

    let env = Env::new().await;
    env.fake.lag(LagOf::NewObjects, Lag::Forever);
    let run = env.setup().await;
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["reason"], "refused");
    assert_eq!(run["can_continue"], true);
    assert_eq!(env.count("select count(*) from graph_tenants").await, 0);
}

#[tokio::test]
async fn secret_lag_within_bound_is_done() {
    let env = Env::new().await;
    env.fake
        .lag(LagOf::NewSecret, Lag::For(Duration::from_millis(150)));
    let run = env.setup().await;
    assert_eq!(run["state"], "done", "{run}");
    assert!(
        run["message"]
            .as_str()
            .unwrap()
            .starts_with("Connected to Fake Org.")
    );
    let tenant = env
        .tenant(run["connection"].as_str().unwrap())
        .await
        .unwrap();
    assert!(!tenant.check_pending);
}

#[tokio::test]
async fn secret_lag_beyond_bound_is_done_and_pending() {
    let env = Env::new().await;
    env.fake
        .lag(LagOf::NewSecret, Lag::For(Duration::from_millis(2500)));
    let run = env.setup().await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["message"], PENDING);
    assert_eq!(run["check_pending"], true);
    let id = run["connection"].as_str().unwrap();
    assert!(env.tenant(id).await.unwrap().check_pending);
    let tenant: Uuid = id.parse().unwrap();

    let (status, answer) = env.check(tenant).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["message"], NOT_ACCEPTED);
    assert!(env.tenant(id).await.unwrap().check_pending);

    // After the lag ends it works, and the connection no longer waits.
    let started = Instant::now();
    loop {
        let (_, answer) = env.check(tenant).await;
        if answer["ok"] == true {
            assert_eq!(answer["message"], "ShareCraft can sign in as its own app.");
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(8), "{answer}");
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(!env.tenant(id).await.unwrap().check_pending);
}

#[tokio::test]
async fn check_again_is_for_known_connections() {
    let env = Env::new().await;
    let (status, _) = env.check(Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sign_in_outcomes() {
    let env = Env::new().await;
    let cases: [(&str, &str, &str, &str); 5] = [
        (
            "65004",
            "declined",
            "failed",
            "The sign-in was declined. Nothing was changed in Microsoft 365.",
        ),
        (
            "53003",
            "conditional_access",
            "failed",
            "Your organisation's Conditional Access rules do not allow this kind of sign-in. Set ShareCraft up by hand instead, with the steps below.",
        ),
        (
            "65001",
            "consent",
            "failed",
            "An administrator has to agree to ShareCraft Setup for your organisation first. Sign in with a Global Administrator, a Privileged Role Administrator or a Cloud Application Administrator.",
        ),
        ("530035", "security_defaults", "failed", SECURITY_DEFAULTS),
        (
            "wrong tenant",
            "wrong_organisation",
            "failed",
            "You signed in to a different organisation from fake.sharepoint.com. Sign in with an account of that organisation. Nothing was changed.",
        ),
    ];
    for (how, reason, state, sentence) in cases {
        let (status, started) = env.start(env.body()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{how}: {started}");
        if let Ok(code) = how.parse::<u64>() {
            env.fake.refuse_authorize(code, 1);
            let location = env.authorize(&started).await;
            let (status, _, page) = env.callback(Some(&env.admin), &location).await;
            assert_eq!(status, StatusCode::OK, "{how}: {page}");
            assert!(page.contains(&html(sentence)), "{how}: {page}");
        } else {
            let mut stranger = env.person(vec![Role::GlobalAdmin]);
            stranger.tid = "11111111-2222-4333-8444-555555555555".to_owned();
            env.approve_as(&started, stranger).await;
        }
        let run = env
            .wait_until_finished(started["run"].as_str().unwrap())
            .await;
        assert_eq!(run["state"], state, "{how}: {run}");
        assert_eq!(run["reason"], reason, "{how}: {run}");
        assert_eq!(run["message"], sentence, "{how}");
        assert_eq!(run["can_continue"], false, "{how}");
    }
    assert_eq!(env.directory_calls(), 0, "no directory call was made");
    let failed: Vec<Value> = env
        .events()
        .await
        .into_iter()
        .filter(|(kind, _)| kind == "graph_signin.failed")
        .map(|(_, detail)| detail)
        .collect();
    assert_eq!(failed.len(), 5);
    // Several connections write events, so their ids need not follow the runs' order.
    let consent = failed
        .iter()
        .find(|detail| detail["reason"] == "consent")
        .expect("the consent failure");
    assert_eq!(consent["step"], "signed_in");
    assert_eq!(consent["purpose"], "setup");
    assert_eq!(env.count("select count(*) from graph_tenants").await, 0);
}

#[tokio::test]
async fn start_answers_an_authorize_url_with_pkce() {
    let env = Env::new().await;
    let (status, started) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let keys: Vec<&String> = started.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["authorize_url", "expires_at", "run"], "{started}");
    assert!(started["expires_at"].as_str().unwrap().contains('T'));
    let url = reqwest::Url::parse(started["authorize_url"].as_str().unwrap()).unwrap();
    assert_eq!(
        url.as_str().split('?').next().unwrap(),
        format!(
            "{}/organizations/oauth2/v2.0/authorize",
            env.fake.graph_base()
        )
    );
    let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], SETUP_CLIENT);
    assert_eq!(query["response_type"], "code");
    assert_eq!(
        query["redirect_uri"],
        format!("{}/api/microsoft365/signin-callback", env.server.origin())
    );
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["prompt"], "select_account");
    assert!(query["scope"].starts_with("openid "), "{query:?}");
    assert!(query["scope"].contains("Application.ReadWrite.All"));
    assert!(!query["scope"].contains("offline_access"));
    // 32 random bytes each, base64url without padding; the challenge is a SHA-256.
    for name in ["state", "nonce", "code_challenge"] {
        let value = &query[name];
        assert_eq!(value.len(), 43, "{name}: {value}");
        assert!(
            value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "{name}: {value}"
        );
    }
    assert_ne!(query["state"], query["nonce"]);
    // A second run gets new values.
    env.cancel(started["run"].as_str().unwrap()).await;
    let (_, again) = env.start(env.body()).await;
    let again = reqwest::Url::parse(again["authorize_url"].as_str().unwrap()).unwrap();
    let again: HashMap<String, String> = again.query_pairs().into_owned().collect();
    for name in ["state", "nonce", "code_challenge"] {
        assert_ne!(again[name], query[name], "{name}");
    }
    // The run waits with the D120 sentence; nothing has reached Microsoft yet.
    let (_, shown) = env.status(started["run"].as_str().unwrap()).await;
    assert_eq!(shown["state"], "cancelled");
    assert!(
        env.fake
            .log()
            .iter()
            .all(|entry| !entry.path.contains("/token"))
    );
}

#[tokio::test]
async fn callback_finishes_setup() {
    let env = Env::new().await;
    let (_, started) = env.start(env.body()).await;
    let run = started["run"].as_str().unwrap().to_owned();
    let (_, waiting) = env.status(&run).await;
    assert_eq!(waiting["state"], "waiting", "{waiting}");
    let location = env.authorize(&started).await;
    assert!(
        location.starts_with(&format!(
            "{}/api/microsoft365/signin-callback?code=",
            env.server.origin()
        )),
        "{location}"
    );
    let (status, headers, page) = env.callback(Some(&env.admin), &location).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        page.contains("Signed in. ShareCraft is finishing the setup. You can close this tab."),
        "{page}"
    );
    assert!(page.contains("/sharing.html#storage"), "{page}");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["referrer-policy"], "no-referrer");
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let done = env.wait_until_finished(&run).await;
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(done["signed_in_as"], "admin@fake.onmicrosoft.com");
    // The code was redeemed once, with the verifier and the same redirect.
    let redeemed = env
        .fake
        .log()
        .iter()
        .filter(|entry| entry.method == "POST" && entry.path.ends_with("/oauth2/v2.0/token"))
        .count();
    assert!(redeemed >= 1);
    assert!(env.made_apps().len() == 1);
}

impl Env {
    /// A second front end on the same database (D98), with the same settings, serving on its
    /// own address. Answers that address; the server runs until the test ends.
    async fn second_front_end(&self) -> (SocketAddr, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = common::config_at(dir.path(), &self.server.db);
        config.graph_test_bases =
            Some(GraphBases::loopback(&self.fake.graph_base(), &self.fake.graph_base()).unwrap());
        config.graph_setup_client = SetupClientSetting::Fixed(SETUP_CLIENT.to_owned());
        let listener = tokio::net::TcpListener::bind(config.addr).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = server::prepare(config).await.unwrap();
        let app = server::router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, dir)
    }
}

#[tokio::test]
async fn callback_reaches_another_front_end() {
    let env = Env::new().await;
    let (other, _dir) = env.second_front_end().await;
    let (_, started) = env.start(env.body()).await;
    let run = started["run"].as_str().unwrap().to_owned();
    let location = env.authorize(&started).await;
    // The proxy sends Microsoft's redirect to the other front end.
    let elsewhere = location.replacen(&env.server.origin(), &format!("http://{other}"), 1);
    assert_ne!(elsewhere, location);
    let (status, _, page) = env.callback(Some(&env.admin), &elsewhere).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        page.contains("Signed in. ShareCraft is finishing the setup."),
        "{page}"
    );
    // The run's task, in the front end that started it, takes the code and finishes.
    let done = env.wait_until_finished(&run).await;
    assert_eq!(done["state"], "done", "{done}");
    // Once only, on either front end.
    for again in [&location, &elsewhere] {
        let (status, _, page) = env.callback(Some(&env.admin), again).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{page}");
    }
    // Nothing of the sign-in is left in the mailbox.
    assert_eq!(
        env.count("select count(*) from graph_signin_callbacks")
            .await,
        0
    );
}
#[tokio::test]
async fn callback_from_another_user_is_refused() {
    let env = Env::new().await;
    let (_, started) = env.start(env.body()).await;
    let run = started["run"].as_str().unwrap().to_owned();
    let location = env.authorize(&started).await;
    let other_admin = env.server.admin("Another admin").await;
    for user in [&env.someone, &other_admin] {
        let (status, _, page) = env.callback(Some(user), &location).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{page}");
        assert!(
            page.contains("This sign-in was started by someone else."),
            "{page}"
        );
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (_, shown) = env.status(&run).await;
    assert_eq!(shown["state"], "waiting", "{shown}");
    assert!(
        !env.fake
            .log()
            .iter()
            .any(|entry| entry.path.ends_with("/token")),
        "the code was not redeemed"
    );
    // The starter still can.
    let (status, _, page) = env.callback(Some(&env.admin), &location).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(env.wait_until_finished(&run).await["state"], "done");
}

#[tokio::test]
async fn callback_without_session_is_refused() {
    let env = Env::new().await;
    let (_, started) = env.start(env.body()).await;
    let run = started["run"].as_str().unwrap().to_owned();
    let location = env.authorize(&started).await;
    let (status, _, page) = env.callback(None, &location).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{page}");
    assert!(page.contains("Sign in to ShareCraft"), "{page}");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (_, shown) = env.status(&run).await;
    assert_eq!(shown["state"], "waiting", "{shown}");
    assert!(
        !env.fake
            .log()
            .iter()
            .any(|entry| entry.path.ends_with("/token"))
    );
}

#[tokio::test]
async fn state_works_once() {
    let env = Env::new().await;
    let (_, started) = env.start(env.body()).await;
    let run = started["run"].as_str().unwrap().to_owned();
    let location = env.authorize(&started).await;
    let (status, _, _) = env.callback(Some(&env.admin), &location).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, page) = env.callback(Some(&env.admin), &location).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{page}");
    assert!(page.contains(EXPIRED_LINK), "{page}");
    assert_eq!(env.wait_until_finished(&run).await["state"], "done");
    let redeemed = env
        .fake
        .log()
        .iter()
        .filter(|entry| {
            entry.method == "POST"
                && entry.path.ends_with("/token")
                && entry.path.starts_with("/organizations/")
        })
        .count();
    assert_eq!(redeemed, 1, "the code was redeemed once");
    // An unknown state, and none, are the same.
    for query in ["?code=x&state=unknown", "?code=x", ""] {
        let (status, _, page) = env
            .callback(
                Some(&env.admin),
                &env.server
                    .url(&format!("/api/microsoft365/signin-callback{query}")),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {page}");
        assert!(page.contains(EXPIRED_LINK), "{page}");
    }
}

#[tokio::test]
async fn expired_state_is_refused() {
    let env = Env::new().await;
    env.set_timing(SigninTiming {
        signin_wait: Duration::from_millis(300),
        ..quick()
    })
    .await;
    let (status, started) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let location = env.authorize(&started).await;
    let run = env
        .wait_until_finished(started["run"].as_str().unwrap())
        .await;
    assert_eq!(run["state"], "expired", "{run}");
    assert_eq!(run["reason"], "expired");
    assert_eq!(
        run["message"],
        "The sign-in was not finished in time. Nothing was changed. Choose Set up with Microsoft to start again."
    );
    let (status, _, page) = env.callback(Some(&env.admin), &location).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{page}");
    assert!(page.contains(EXPIRED_LINK), "{page}");
    assert_eq!(env.directory_calls(), 0);
    assert!(
        !env.fake
            .log()
            .iter()
            .any(|entry| entry.path.ends_with("/token"))
    );
}

#[tokio::test]
async fn error_callback_fails_the_run_with_its_sentence() {
    let env = Env::new().await;
    let (_, started) = env.start(env.body()).await;
    let run = started["run"].as_str().unwrap().to_owned();
    env.fake.refuse_authorize(530_035, 1);
    let location = env.authorize(&started).await;
    assert!(location.contains("error=access_denied"), "{location}");
    let (status, headers, page) = env.callback(Some(&env.admin), &location).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains(&html(SECURITY_DEFAULTS)), "{page}");
    assert_eq!(headers["referrer-policy"], "no-referrer");
    let done = env.wait_until_finished(&run).await;
    assert_eq!(done["state"], "failed", "{done}");
    assert_eq!(done["reason"], "security_defaults");
    assert_eq!(done["message"], SECURITY_DEFAULTS);
    assert_eq!(done["can_continue"], false);
    // The state is spent: the same answer again is the expired one.
    let (status, _, page) = env.callback(Some(&env.admin), &location).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{page}");
    // Microsoft's own words are never shown.
    assert!(!page.contains("The sign-in was refused"), "{page}");
}

#[tokio::test]
async fn cancel_while_waiting_ends_the_run() {
    let env = Env::new().await;
    // The run's own check is the default two seconds: the cancel route ends the wait itself.
    env.set_timing(SigninTiming {
        wait_check: Duration::from_secs(2),
        ..quick()
    })
    .await;
    let (_, started) = env.start(env.body()).await;
    let run = started["run"].as_str().unwrap().to_owned();
    let location = env.authorize(&started).await;
    let (status, answer) = env.cancel(&run).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({ "cancelled": true }));
    let (_, answer) = env.status(&run).await;
    assert_eq!(answer["state"], "cancelled");
    assert_eq!(answer["message"], "Cancelled. Nothing more was changed.");
    assert_eq!(answer["can_continue"], false);
    // A later callback for it does nothing.
    let (status, _, page) = env.callback(Some(&env.admin), &location).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{page}");
    assert!(page.contains(EXPIRED_LINK), "{page}");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        !env.fake
            .log()
            .iter()
            .any(|entry| entry.path.ends_with("/token")),
        "nothing was redeemed"
    );
    assert_eq!(
        env.kinds().await,
        ["graph_signin.started", "graph_signin.cancelled"]
    );
    let (_, answer) = env.status(&run).await;
    assert_eq!(answer["state"], "cancelled");
    // And another run may begin at once.
    let (status, _) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // A cancelled run cannot be cancelled again.
    let (status, answer) = env.cancel(&run).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"], "signin_finished");
}

#[tokio::test]
async fn http_lan_origin_is_refused() {
    let env = Env::new().await;
    for origin in [
        "http://192.168.1.10:8787",
        "http://sharecraft.lan",
        "http://[::1]:8787",
    ] {
        let mut body = env.body();
        body["origin"] = json!(origin);
        let (status, answer) = env.start(body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{origin}: {answer}");
        assert_eq!(answer["error"], "origin_not_https", "{origin}");
        assert_eq!(
            answer["message"],
            "Microsoft only sends sign-ins back to https addresses or to this computer. Open ShareCraft at its https address to use these, or set it up by hand below."
        );
    }
    for origin in ["javascript:x", "https://a/b", ""] {
        let mut body = env.body();
        body["origin"] = json!(origin);
        let (status, answer) = env.start(body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{origin}: {answer}");
        assert_eq!(answer["error"], "bad_origin", "{origin}");
    }
    // Without an origin the body is not the one expected.
    let (status, answer) = env
        .call_as(
            &env.admin,
            Method::POST,
            "/api/settings/microsoft365/signins",
            Some(json!({ "purpose": "setup", "address": ADDRESS })),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    // https anywhere and http on this computer are allowed.
    for origin in ["https://share.example.com", "http://localhost:8787"] {
        let mut body = env.body();
        body["origin"] = json!(origin);
        let (status, answer) = env.start(body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{origin}: {answer}");
        env.cancel(answer["run"].as_str().unwrap()).await;
    }
    assert_eq!(env.count("select count(*) from graph_signin_runs").await, 2);
}

#[tokio::test]
async fn cancel_while_working() {
    let env = Env::new().await;
    // The new secret is not accepted for a long time: the run is working at its last step.
    env.fake.lag(LagOf::NewSecret, Lag::Forever);
    env.set_timing(SigninTiming {
        secret_waits: vec![Duration::from_millis(40)],
        secret_bound: Duration::from_secs(60),
        ..quick()
    })
    .await;
    let (_, started) = env.start(env.body()).await;
    let run = started["run"].as_str().unwrap().to_owned();
    env.approve(&started).await;
    let started_at = Instant::now();
    loop {
        let (_, answer) = env.status(&run).await;
        if answer["step"] == "check" && answer["state"] == "working" {
            assert_eq!(
                answer["message"],
                "Waiting for Microsoft to accept the new secret. This can take a few minutes."
            );
            break;
        }
        assert!(started_at.elapsed() < Duration::from_secs(20), "{answer}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let (status, _) = env.cancel(&run).await;
    assert_eq!(status, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let calls = env.fake.log().len();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(env.fake.log().len(), calls, "a request followed the cancel");
    }
    let (_, answer) = env.status(&run).await;
    assert_eq!(answer["state"], "cancelled");
    assert_eq!(answer["can_continue"], true, "{answer}");
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .contains("Choose Continue setup"),
        "{answer}"
    );
    // The connection was saved, and waits for Microsoft.
    let tenant = env
        .tenant(answer["connection"].as_str().unwrap())
        .await
        .unwrap();
    assert!(tenant.check_pending);
    // Continuing finds the connection and its secret again, and goes on to the check.
    env.set_timing(quick()).await;
    let again = env.continue_run(&answer).await;
    assert_eq!(again["state"], "done", "{again}");
    assert_eq!(env.made_apps().len(), 1);
}

#[tokio::test]
async fn cancel_during_the_object_wait_stops_before_consent() {
    let env = Env::new().await;
    env.fake
        .lag(LagOf::NewObjects, Lag::For(Duration::from_millis(1200)));
    env.set_timing(SigninTiming {
        object_bound: Duration::from_secs(10),
        ..quick()
    })
    .await;
    let (_, started) = env.start(env.body()).await;
    let run = started["run"].as_str().unwrap().to_owned();
    env.approve(&started).await;
    let started_at = Instant::now();
    loop {
        let (_, answer) = env.status(&run).await;
        if answer["step"] == "permission" {
            break;
        }
        assert!(started_at.elapsed() < Duration::from_secs(20), "{answer}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, _) = env.cancel(&run).await;
    assert_eq!(status, StatusCode::OK);
    // Let the object wait end and the task notice.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert!(
        !env.fake
            .log()
            .iter()
            .any(|entry| entry.method == "POST" && entry.path.contains("appRoleAssignedTo")),
        "consent was given after the cancel"
    );
    assert!(
        !env.kinds()
            .await
            .contains(&"graph_setup.consented".to_owned())
    );
    let (_, answer) = env.status(&run).await;
    assert_eq!(answer["state"], "cancelled");
}

#[tokio::test]
async fn cancel_works_without_its_task() {
    let env = Env::new().await;
    let run = Uuid::new_v4();
    env.server
        .records_db()
        .begin_signin_run(
            &NewSigninRun {
                id: run,
                purpose: SigninPurpose::Setup,
                started_by: env.admin.id,
                host: ADDRESS.to_owned(),
                connection: Uuid::new_v4(),
                name: "Orphan".to_owned(),
                library_address: None,
                continued_from: None,
                site_role: "read".to_owned(),
            },
            OffsetDateTime::now_utc() - time::Duration::minutes(30),
        )
        .await
        .unwrap();
    let (status, answer) = env.cancel(&run.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (_, answer) = env.status(&run.to_string()).await;
    assert_eq!(answer["state"], "cancelled");
    let (status, answer) = env.cancel(&run.to_string()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["error"], "signin_finished");
    let (status, _) = env.cancel(&Uuid::new_v4().to_string()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Begins a run in the database with no task behind it, as a restart leaves one.
async fn orphan_run(env: &Env, purpose: SigninPurpose) -> String {
    let run = Uuid::new_v4();
    env.server
        .records_db()
        .begin_signin_run(
            &NewSigninRun {
                id: run,
                purpose,
                started_by: env.admin.id,
                host: ADDRESS.to_owned(),
                connection: Uuid::new_v4(),
                name: "Orphan".to_owned(),
                library_address: None,
                continued_from: None,
                site_role: "read".to_owned(),
            },
            OffsetDateTime::now_utc() - time::Duration::minutes(30),
        )
        .await
        .unwrap();
    run.to_string()
}

#[tokio::test]
async fn a_run_that_keeps_recording_is_not_stale_however_old_it_is() {
    let env = Env::new().await;
    // A live run: its task records the wait every poll, so its heartbeat is recent.
    let (_, first) = env.start(env.body()).await;
    let first_run = first["run"].as_str().unwrap().to_owned();
    sqlx::query("update graph_signin_runs set started_at = now() - interval '40 minutes'")
        .execute(env.server.records_db().test_pool())
        .await
        .unwrap();
    let (_, shown) = env.status(&first_run).await;
    assert_eq!(shown["state"], "waiting", "{shown}");
    let (_, summary) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert_eq!(
        summary["active_run"]["run"],
        first_run.as_str(),
        "{summary}"
    );
    let (status, answer) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "signin_busy");
    assert_eq!(
        env.count("select count(*) from graph_signin_runs where reason = 'stopped'")
            .await,
        0
    );

    // A run with no task goes quiet and is stale after the stale time; a grant says to start
    // again, because only a setup can be continued.
    let (_, answer) = env.cancel(&first_run).await;
    assert_eq!(answer["cancelled"], true);
    let grant = orphan_run(&env, SigninPurpose::Grant).await;
    env.set_timing(SigninTiming {
        stale_after: Duration::from_millis(100),
        ..quick()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, old) = env.status(&grant).await;
    assert_eq!(old["state"], "failed", "{old}");
    assert_eq!(old["reason"], "stopped");
    assert_eq!(
        old["message"],
        "The sign-in stopped part way, perhaps because ShareCraft restarted. Start again."
    );
    assert_eq!(old["can_continue"], false);
}

#[tokio::test]
async fn stale_run_does_not_block_a_new_one() {
    let env = Env::new().await;
    // A run whose task is gone: nothing records for it any more.
    let first_run = orphan_run(&env, SigninPurpose::Setup).await;
    // Busy at first.
    let (status, answer) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "signin_busy");
    assert_eq!(
        answer["message"],
        "Another Microsoft sign-in is in progress. Wait for it, or cancel it."
    );
    // Then it is old.
    env.set_timing(SigninTiming {
        stale_after: Duration::from_millis(100),
        ..quick()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, old) = env.status(&first_run).await;
    assert_eq!(old["state"], "failed", "{old}");
    assert_eq!(old["reason"], "stopped");
    assert_eq!(
        old["message"],
        "The sign-in stopped part way, perhaps because ShareCraft restarted. Choose Continue setup."
    );
    assert_eq!(old["can_continue"], true);
    let (_, shown) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert!(shown["active_run"].is_null(), "{shown}");
    assert_eq!(shown["last_run"]["reason"], "stopped");
    // A new run begins, and marks the old one failed in the database.
    let (status, second) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{second}");
    assert_eq!(
        env.count(
            "select count(*) from graph_signin_runs where state = 'failed' and reason = 'stopped'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn status_never_carries_the_state() {
    let env = Env::new().await;
    let (_, started) = env.start(env.body()).await;
    let url = reqwest::Url::parse(started["authorize_url"].as_str().unwrap()).unwrap();
    let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
    let hidden = [&query["state"], &query["nonce"], &query["code_challenge"]];
    let run = started["run"].as_str().unwrap();
    for _ in 0..3 {
        let (status, answer) = env.status(run).await;
        assert_eq!(status, StatusCode::OK);
        let text = answer.to_string();
        for value in hidden {
            assert!(!text.contains(value.as_str()), "{text}");
        }
        assert!(!text.contains("authorize_url"), "{text}");
        assert_eq!(answer["state"], "waiting");
        assert_eq!(answer["message"], WAITING);
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    // The settings answer says the same, without them.
    let (_, shown) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert_eq!(shown["active_run"]["message"], WAITING);
    for text in env.seen.lock().unwrap().iter() {
        for value in hidden {
            assert!(!text.contains(value.as_str()), "{text}");
        }
    }
}

#[tokio::test]
async fn admin_only_and_one_at_a_time() {
    let env = Env::new().await;
    let id = Uuid::new_v4();
    for (method, path, body) in [
        (
            Method::POST,
            "/api/settings/microsoft365/signins".to_owned(),
            Some(env.body()),
        ),
        (
            Method::GET,
            format!("/api/settings/microsoft365/signins/{id}"),
            None,
        ),
        (
            Method::DELETE,
            format!("/api/settings/microsoft365/signins/{id}"),
            None,
        ),
        (
            Method::POST,
            format!("/api/settings/microsoft365/tenants/{id}/check"),
            None,
        ),
    ] {
        let (status, answer) = env
            .call_as(&env.someone, method.clone(), &path, body, true)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {answer}");
    }
    assert!(env.fake.log().is_empty(), "nothing reached Microsoft");

    let (status, first) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let (status, second) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{second}");
    assert_eq!(second["error"], "signin_busy");
    assert_eq!(
        env.count("select count(*) from graph_signin_runs").await,
        1,
        "the second start made no run"
    );
}

#[tokio::test]
async fn sixth_connection_is_refused_before_sign_in() {
    let env = Env::new().await;
    let config = env.fake.config();
    for name in ["a", "b", "c", "d", "e"] {
        let (status, answer) = env
            .call(
                Method::PUT,
                &format!("/api/settings/microsoft365/tenants/{}", Uuid::new_v4()),
                Some(json!({
                    "name": name,
                    "address": format!("{name}.sharepoint.com"),
                    "client_id": config.client_id,
                    "client_secret": config.secret,
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
    let calls = env.fake.log().len();
    let (status, answer) = env
        .start(json!({ "purpose": "setup", "address": "f.sharepoint.com" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "too_many");
    assert_eq!(env.fake.log().len(), calls);
    assert_eq!(env.count("select count(*) from graph_signin_runs").await, 0);
}

#[tokio::test]
async fn library_on_another_host_is_refused_before_sign_in() {
    let env = Env::new().await;
    let mut body = env.body();
    body["library"] = json!("https://other.sharepoint.com/sites/x/Documents");
    let (status, answer) = env.start(body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "tenant_sign_in_failed");
    assert_eq!(
        answer["message"],
        "That library is not on fake.sharepoint.com."
    );
    assert!(env.fake.log().is_empty());
    assert_eq!(env.count("select count(*) from graph_signin_runs").await, 0);
}

#[tokio::test]
async fn bad_requests_are_refused_before_sign_in() {
    let env = Env::new().await;
    for (body, error) in [
        (
            json!({ "purpose": "wander", "address": ADDRESS }),
            "invalid_request",
        ),
        (
            json!({ "purpose": "setup", "address": ADDRESS, "tenant": Uuid::new_v4() }),
            "invalid_request",
        ),
        (
            json!({ "purpose": "setup", "address": ADDRESS, "name": "a\u{7}b" }),
            "invalid_name",
        ),
        (
            json!({ "purpose": "setup", "address": ADDRESS, "name": "x".repeat(81) }),
            "invalid_name",
        ),
        (
            json!({ "purpose": "setup", "address": "example.com" }),
            "tenant_sign_in_failed",
        ),
        (json!({ "purpose": "setup" }), "tenant_sign_in_failed"),
        (
            json!({ "purpose": "setup", "address": ADDRESS, "colour": "red" }),
            "bad_request",
        ),
        (
            json!({ "purpose": "grant", "address": ADDRESS }),
            "invalid_request",
        ),
    ] {
        let (status, answer) = env.start(body.clone()).await;
        assert!(status.is_client_error(), "{body}: {answer}");
        assert_eq!(answer["error"], error, "{body}: {answer}");
    }
    assert_eq!(env.count("select count(*) from graph_signin_runs").await, 0);
}

#[tokio::test]
async fn continue_is_only_for_a_failed_or_cancelled_setup_run() {
    let env = Env::new().await;
    let done = env.setup().await;
    assert_eq!(done["state"], "done");
    // A finished run.
    let (status, answer) = env
        .start(json!({ "purpose": "setup", "continue": done["run"] }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    // No such run.
    let (status, _) = env
        .start(json!({ "purpose": "setup", "continue": Uuid::new_v4() }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A run that is going.
    let (_, going) = env
        .start(json!({ "purpose": "setup", "address": "g.sharepoint.com" }))
        .await;
    let (status, answer) = env
        .start(json!({ "purpose": "setup", "continue": going["run"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "signin_busy");
    // Another address than the run's.
    let run = going["run"].as_str().unwrap();
    env.cancel(run).await;
    let (status, answer) = env
        .start(json!({ "purpose": "setup", "continue": going["run"], "address": ADDRESS }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    let (status, answer) = env
        .start(
            json!({ "purpose": "setup", "continue": going["run"], "address": "h.sharepoint.com" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
}

#[tokio::test]
async fn no_setup_client_hides_and_answers_404() {
    let env = Env::build(None, false).await;
    let (status, answer) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["signin_available"], false, "{answer}");
    let (status, answer) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert_eq!(answer["error"], "signin_unavailable");
}

#[tokio::test]
async fn settings_answer_has_the_new_fields() {
    let env = Env::new().await;
    let (_, shown) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert_eq!(shown["signin_available"], true);
    assert!(shown["active_run"].is_null());
    assert!(shown["last_run"].is_null());

    let run = env.setup().await;
    let (_, shown) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert!(shown["active_run"].is_null(), "{shown}");
    assert_eq!(shown["last_run"]["state"], "done");
    assert_eq!(shown["last_run"]["run"], run["run"]);
    let tenant = &shown["tenants"][0];
    assert_eq!(tenant["set_up_by"], "signin");
    assert_eq!(tenant["check_pending"], false);
    let text = shown.to_string();
    assert!(
        !text.contains("key_id") && !text.contains("secret_key"),
        "{text}"
    );

    // A connection typed by hand, with a secret that ends soon.
    let config = env.fake.config();
    let id = Uuid::new_v4();
    let soon = OffsetDateTime::now_utc().date() + time::Duration::days(10);
    let put = json!({
        "name": "By hand",
        "address": "hand.sharepoint.com",
        "client_id": config.client_id,
        "client_secret": config.secret,
        "secret_expires": soon.to_string(),
    });
    let (status, answer) = env
        .call(
            Method::PUT,
            &format!("/api/settings/microsoft365/tenants/{id}"),
            Some(put.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["set_up_by"], "manual");
    assert_eq!(answer["check_pending"], false);
    // Renew secret is for connections ShareCraft set up, so a hand-made one is not told to use it.
    let by_hand = format!(
        "The client secret stops working on {soon}. Make a new one in Microsoft Entra and set it here before then."
    );
    assert_eq!(answer["secret_warning"], by_hand.as_str());
    let (_, shown) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    let hand_made = shown["tenants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "By hand")
        .unwrap();
    assert_eq!(hand_made["secret_warning"], by_hand.as_str());

    // A connection the sign-in made is.
    sqlx::query("update graph_tenants set secret_expires = $1 where set_up_by = 'signin'")
        .bind(soon)
        .execute(env.server.records_db().test_pool())
        .await
        .unwrap();
    let (_, shown) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    let made = shown["tenants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["set_up_by"] == "signin")
        .unwrap();
    assert_eq!(
        made["secret_warning"],
        format!(
            "The client secret stops working on {soon}. Choose Renew secret, or make a new one in Microsoft Entra and set it here."
        )
    );

    // Without the setup app, the warning is as it was.
    let plain = Env::build(None, false).await;
    let (status, answer) = plain
        .call(
            Method::PUT,
            &format!("/api/settings/microsoft365/tenants/{id}"),
            Some(put),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer["secret_warning"],
        format!(
            "The client secret stops working on {soon}. Make a new one in Microsoft Entra and set it here before then."
        )
    );
}

#[tokio::test]
async fn old_runs_are_swept() {
    let env = Env::new().await;
    let run = env.setup().await;
    assert_eq!(run["state"], "done");
    let state = env.server.app_state().await;
    let now = OffsetDateTime::now_utc();
    server::sweep_once(&state, now + time::Duration::days(1)).await;
    assert_eq!(env.count("select count(*) from graph_signin_runs").await, 1);
    server::sweep_once(&state, now + time::Duration::days(31)).await;
    assert_eq!(env.count("select count(*) from graph_signin_runs").await, 0);
}

#[tokio::test]
async fn a_stopped_runs_secret_is_forgotten_and_named() {
    const KEY: &str = "12345678-1234-4234-8234-123456789abc";
    const VALUE: &[u8] = b"stray-client-secret-value-9931";
    let env = Env::new().await;
    let state = env.server.app_state().await;
    let db = env.server.records_db();
    let run: Uuid = orphan_run(&env, SigninPurpose::Renew)
        .await
        .parse()
        .unwrap();
    let connection = db.signin_run(run).await.unwrap().unwrap().connection;
    let secret = state
        .secret_store()
        .put(state.db(), VALUE, &secret_context(connection))
        .await
        .unwrap();
    db.set_signin_ids(
        run,
        &records::SigninIds {
            new_key_id: Some(KEY.to_owned()),
            new_secret: Some(secret),
            ..records::SigninIds::default()
        },
    )
    .await
    .unwrap();
    const LEFT: &str = "select count(*) from events where kind = 'graph_setup.secret_left'";

    // The run is live as far as anyone can tell, so nothing is touched.
    let now = OffsetDateTime::now_utc();
    server::sweep_once(&state, now).await;
    assert_eq!(env.count("select count(*) from secrets").await, 1);
    assert_eq!(env.count(LEFT).await, 0);

    // Once it has been quiet for the stale time, the sealed secret is forgotten and the key named.
    server::sweep_once(&state, now + time::Duration::hours(1)).await;
    assert_eq!(env.count("select count(*) from secrets").await, 0);
    assert_eq!(env.count(LEFT).await, 1);
    let events = env.events().await;
    let (_, detail) = events
        .iter()
        .find(|(kind, _)| kind == "graph_setup.secret_left")
        .unwrap();
    assert_eq!(detail["key_id"], KEY);
    assert!(!detail.to_string().contains("stray-client-secret"));
    // Once only.
    server::sweep_once(&state, now + time::Duration::hours(2)).await;
    assert_eq!(env.count(LEFT).await, 1);
    assert!(
        db.signin_run(run)
            .await
            .unwrap()
            .unwrap()
            .new_secret
            .is_none(),
        "the run no longer points at the secret"
    );
}

#[tokio::test]
async fn starting_a_run_forgets_the_secret_of_one_that_stopped() {
    const KEY: &str = "12345678-1234-4234-8234-123456789abd";
    let env = Env::new().await;
    let state = env.server.app_state().await;
    let db = env.server.records_db();
    // A setup that stopped after its secret was made, before the connection was saved.
    let run: Uuid = orphan_run(&env, SigninPurpose::Setup)
        .await
        .parse()
        .unwrap();
    let connection = db.signin_run(run).await.unwrap().unwrap().connection;
    let secret = state
        .secret_store()
        .put(
            state.db(),
            b"made-then-stopped",
            &secret_context(connection),
        )
        .await
        .unwrap();
    db.set_signin_ids(
        run,
        &records::SigninIds {
            signed_in_as: Some("admin@fake.onmicrosoft.com".to_owned()),
            new_key_id: Some(KEY.to_owned()),
            new_secret: Some(secret),
            ..records::SigninIds::default()
        },
    )
    .await
    .unwrap();
    env.set_timing(SigninTiming {
        stale_after: Duration::from_millis(100),
        ..quick()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (status, started) = env
        .start(json!({ "purpose": "setup", "continue": run }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(env.count("select count(*) from secrets").await, 0);
    let events = env.events().await;
    let (_, detail) = events
        .iter()
        .find(|(kind, _)| kind == "graph_setup.secret_left")
        .unwrap();
    assert_eq!(detail["key_id"], KEY);
}

/// Runs [`signin_leak_scenario`] in a child process of this test binary, so the server's log
/// lines (standard error) are captured, and scans everything the child wrote.
#[test]
fn no_secret_token_or_code_in_any_answer_event_or_log() {
    let dir = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "signin_leak_scenario",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(INNER, dir.path())
        .output()
        .unwrap();
    let mut written = String::from_utf8_lossy(&output.stdout).into_owned();
    written.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(
        output.status.success() && written.contains(DONE),
        "the scenario failed:\n{written}"
    );
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap_or_default();
    let (secrets, states, answers) = (read("secrets"), read("states_and_codes"), read("answers"));
    let secrets: Vec<&str> = secrets.lines().filter(|l| !l.is_empty()).collect();
    let states: Vec<&str> = states.lines().filter(|l| !l.is_empty()).collect();
    assert!(
        secrets.len() >= 2,
        "secrets and tokens were issued: {secrets:?}"
    );
    assert!(
        states.len() >= 5,
        "states, nonces and a code: {}",
        states.len()
    );
    assert!(answers.len() > 500, "the answers and events were written");
    for needle in secrets.iter().chain(states.iter()) {
        assert!(
            !written.contains(needle),
            "a secret is in the output of the scenario"
        );
        assert!(
            !answers.contains(needle),
            "a secret is in an answer or an event"
        );
    }
}

/// A declined sign-in, a full setup with a first library, a connection check and the settings
/// answer; then every answer (but the start answers' state and nonce), event and log line is scanned
/// by the parent. Run only by [`no_secret_token_or_code_in_any_answer_event_or_log`].
#[tokio::test]
#[ignore = "run in a child process by no_secret_token_or_code_in_any_answer_event_or_log"]
async fn signin_leak_scenario() {
    let Some(dir) = std::env::var_os(INNER) else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let env = Env::new().await;
    env.fake.add_drive("team", "Documents").unwrap();

    let (_, started) = env.start(env.body()).await;
    env.fake.refuse_authorize(65004, 1);
    let location = env.authorize(&started).await;
    env.callback(Some(&env.admin), &location).await;
    env.wait_until_finished(started["run"].as_str().unwrap())
        .await;

    let mut body = env.body();
    body["library"] = json!(LIBRARY);
    let (_, started) = env.start(body).await;
    env.status(started["run"].as_str().unwrap()).await;
    env.approve(&started).await;
    let run = env
        .wait_until_finished(started["run"].as_str().unwrap())
        .await;
    assert_eq!(run["state"], "done", "{run}");
    let tenant: Uuid = run["connection"].as_str().unwrap().parse().unwrap();
    env.check(tenant).await;
    env.call(Method::GET, "/api/settings/microsoft365", None)
        .await;

    // The events, whole.
    let events: Vec<(String,)> = sqlx::query_as("select detail::text from events")
        .fetch_all(env.server.records_db().test_pool())
        .await
        .unwrap();
    let runs: Vec<(String,)> = sqlx::query_as(
        "select concat_ws(' ', step, message, reason, signed_in_as, app_object_id, app_id) \
         from graph_signin_runs",
    )
    .fetch_all(env.server.records_db().test_pool())
    .await
    .unwrap();

    let mut secrets = env.fake.secrets_issued();
    secrets.extend(env.fake.delegated_tokens_issued());
    // The states, nonces and authorization codes: the start answers carry the first two, once.
    let mut states_and_codes = env.codes.lock().unwrap().clone();
    states_and_codes.extend(
        env.fake
            .authorize_requests()
            .into_iter()
            .map(|asked| asked.nonce),
    );
    // The start answers carry the state and the nonce, once, and nothing else secret.
    for text in env.starts.lock().unwrap().iter() {
        for secret in &secrets {
            assert!(!text.contains(secret), "a secret is in a start answer");
        }
    }
    let mut answers = env.seen.lock().unwrap().join("\n");
    for (detail,) in events {
        answers.push('\n');
        answers.push_str(&detail);
    }
    for (row,) in runs {
        answers.push('\n');
        answers.push_str(&row);
    }
    std::fs::write(dir.join("secrets"), secrets.join("\n")).unwrap();
    std::fs::write(dir.join("states_and_codes"), states_and_codes.join("\n")).unwrap();
    std::fs::write(dir.join("answers"), answers).unwrap();
    println!("{DONE}");
}

// ---- a saved setup client (D116, D117) ---------------------------------------------------------

impl Env {
    /// An environment that leaves the setup client to the saved setting, saved through a setup
    /// command with the callback address of each of `origins`.
    async fn with_saved_client(origins: &[&str]) -> Env {
        let env = Env::build_setting(None, SetupClientSetting::Unset).await;
        let db = env.server.records_db();
        for (at, origin) in origins.iter().enumerate() {
            let hash = [u8::try_from(at).unwrap() + 1; 32];
            let now = OffsetDateTime::now_utc();
            db.make_setup_command(
                &hash,
                origin,
                env.admin.id,
                now,
                time::Duration::minutes(15),
            )
            .await
            .unwrap();
            db.use_setup_command(
                &hash,
                SETUP_CLIENT,
                &env.fake.config().tenant_id,
                &format!("{origin}/api/microsoft365/signin-callback"),
                now,
            )
            .await
            .unwrap();
        }
        env
    }
}

#[tokio::test]
async fn unregistered_address_is_409() {
    let env = Env::with_saved_client(&["https://share.example.com"]).await;
    let (status, answer) = env.start(env.body()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"], "address_not_registered");
    assert_eq!(
        answer["message"],
        "ShareCraft Setup does not know this address yet. Make a new setup command from this address."
    );
    assert_eq!(env.count("select count(*) from graph_signin_runs").await, 0);
    assert!(env.fake.log().is_empty(), "nothing reached Microsoft");
}

#[tokio::test]
async fn registered_address_signs_in_with_the_saved_client() {
    // The test server's own origin is known only once it runs: register it and another.
    let env = Env::with_saved_client(&[]).await;
    let own = env.server.origin();
    let db = env.server.records_db();
    for (hash, origin) in [
        ([1_u8; 32], "https://share.example.com"),
        ([2; 32], own.as_str()),
    ] {
        let now = OffsetDateTime::now_utc();
        db.make_setup_command(
            &hash,
            origin,
            env.admin.id,
            now,
            time::Duration::minutes(15),
        )
        .await
        .unwrap();
        db.use_setup_command(
            &hash,
            SETUP_CLIENT,
            &env.fake.config().tenant_id,
            &format!("{origin}/api/microsoft365/signin-callback"),
            now,
        )
        .await
        .unwrap();
    }
    let (_, settings) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    let client = &settings["setup_client"];
    assert_eq!(client["source"], "saved", "{settings}");
    assert!(
        client["registered_at"].as_str().unwrap().contains('T'),
        "{client}"
    );
    assert_eq!(
        client["redirect_uris"],
        json!([
            "https://share.example.com/api/microsoft365/signin-callback",
            format!("{own}/api/microsoft365/signin-callback"),
        ])
    );
    let run = env.setup().await;
    assert_eq!(run["state"], "done", "{run}");
    let asked = env.fake.authorize_requests();
    assert_eq!(asked[0].client_id, SETUP_CLIENT);
    assert_eq!(
        asked[0].redirect_uri,
        format!("{own}/api/microsoft365/signin-callback")
    );
}

#[tokio::test]
async fn environment_and_built_in_clients_take_any_allowed_address() {
    let env = Env::new().await;
    let (_, settings) = env
        .call(Method::GET, "/api/settings/microsoft365", None)
        .await;
    assert_eq!(settings["setup_client"]["source"], "environment");
    assert!(settings["setup_client"]["registered_at"].is_null());
    assert_eq!(settings["setup_client"]["redirect_uris"], json!([]));
    let mut body = env.body();
    body["origin"] = json!("https://anywhere.example.com");
    let (status, answer) = env.start(body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
}
