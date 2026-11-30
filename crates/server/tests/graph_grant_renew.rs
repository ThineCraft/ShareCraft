//! Granting a site and renewing the client secret with a quick administrator sign-in, through the
//! routes, with the fake Graph standing in for Microsoft; and a second front end that finds the
//! secret renewed underneath it. Every id, code and secret here is made up.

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
use std::time::{Duration, Instant};

use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Admin, Config, DirStep, FakeGraph, Lag, LagOf, Role};
use records::{
    NewGraphState, NewSigninRun, NewSource, SigninPurpose, SigninState, SourceKind, SourceMode,
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::graph::{GraphBases, Graphs, secret_context};
use server::graph_signin::SigninTiming;
use server::source_sync::sync_once;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

const ADDRESS: &str = "fake.sharepoint.com";
const LIBRARY: &str = "https://fake.sharepoint.com/sites/team/Documents";
const SETUP_CLIENT: &str = "3a5b1c2d-0000-4000-8000-1234567890ab";

const WAITING: &str = "Waiting for you to sign in to Microsoft in the other tab.";
const GRANTED: &str = "Access is granted and the library is approved.";
const NOT_LET_IN: &str = "Access is granted, but SharePoint has not let ShareCraft in yet. \
     Choose Check in a few minutes.";
const NOT_A_MEMBER: &str = "Microsoft 365 did not let this account grant access to the site. \
     That needs a SharePoint Administrator who is also a member of the site.";
const HAND_MADE: &str = "This connection was set up by hand. Renew its secret in Microsoft Entra.";
const NOT_ACCEPTED: &str = "Microsoft did not accept the new secret within five minutes, so \
     ShareCraft removed it and kept the old one. Try again later.";
const REMOVED_WHILE: &str =
    "The connection was removed while the secret was renewed. Nothing was kept.";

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

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    /// Every answer's text but the start answers', which carry the user code once.
    seen: std::sync::Mutex<Vec<String>>,
}

impl Env {
    async fn new() -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
            config.graph_setup_client =
                server::config::SetupClientSetting::Fixed(SETUP_CLIENT.to_owned());
        })
        .await;
        let admin = server.admin("Graph admin").await;
        server
            .app_state()
            .await
            .graphs()
            .set_signin_timing_for_tests(quick());
        Env {
            server,
            fake,
            admin,
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    async fn set_timing(&self, timing: SigninTiming) {
        self.server
            .app_state()
            .await
            .graphs()
            .set_signin_timing_for_tests(timing);
    }

    async fn call_keeping(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        keep: bool,
    ) -> (StatusCode, Value) {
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
        if keep {
            self.seen.lock().unwrap().push(text.clone());
        }
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.call_keeping(method, path, body, true).await
    }

    /// `POST /signins`, with this server's origin unless the body names one.
    async fn start(&self, mut body: Value) -> (StatusCode, Value) {
        if let Value::Object(map) = &mut body {
            map.entry("origin")
                .or_insert_with(|| json!(self.server.origin()));
        }
        self.call_keeping(
            Method::POST,
            "/api/settings/microsoft365/signins",
            Some(body),
            false,
        )
        .await
    }

    async fn status(&self, run: &str) -> (StatusCode, Value) {
        self.call(
            Method::GET,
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

    fn person(&self, roles: Vec<Role>, sites: &[&str]) -> Admin {
        Admin {
            tid: self.fake.config().tenant_id,
            name: "admin@fake.onmicrosoft.com".to_owned(),
            roles,
            sites: sites.iter().map(|s| (*s).to_owned()).collect(),
        }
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

    /// Starts a run, signs in as `person`, and answers the finished run's status.
    async fn run_as(&self, body: Value, person: Admin) -> Value {
        let (status, answer) = self.start(body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
        self.sign_in(&answer, person).await;
        self.wait_until_finished(answer["run"].as_str().unwrap())
            .await
    }

    /// Signs `person` in through a start answer's `authorize_url`: the fake answers at once
    /// with a `302` back to ShareCraft, which is followed with the administrator's cookie.
    async fn sign_in(&self, answer: &Value, person: Admin) {
        self.fake.set_authorize_admin(person);
        let browser = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let url = answer["authorize_url"].as_str().expect("an authorize_url");
        let response = browser.get(url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND, "{url}");
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        let back = browser
            .get(&location)
            .header("Cookie", &self.admin.cookie)
            .send()
            .await
            .unwrap();
        let status = back.status();
        let page = back.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{page}");
    }

    /// A connection made by sign-in (with the first library when `library`).
    async fn connected_with(&self, library: bool) -> Uuid {
        let mut body = json!({ "purpose": "setup", "address": ADDRESS, "name": "Fake Org" });
        if library {
            body["library"] = json!(LIBRARY);
        }
        let run = self
            .run_as(body, self.person(vec![Role::GlobalAdmin], &["*"]))
            .await;
        assert_eq!(run["state"], "done", "{run}");
        run["connection"].as_str().unwrap().parse().unwrap()
    }

    async fn connected(&self) -> Uuid {
        self.connected_with(false).await
    }

    async fn grant(&self, tenant: Uuid, person: Admin) -> Value {
        self.run_as(
            json!({ "purpose": "grant", "tenant": tenant, "address": LIBRARY }),
            person,
        )
        .await
    }

    fn sharepoint_admin(&self) -> Admin {
        self.person(vec![Role::SharePointAdmin], &["team"])
    }

    async fn renew(&self, tenant: Uuid) -> Value {
        self.run_as(
            json!({ "purpose": "renew", "tenant": tenant }),
            self.person(vec![Role::GlobalAdmin], &["*"]),
        )
        .await
    }

    async fn kinds(&self) -> Vec<String> {
        let events: Vec<(String,)> =
            sqlx::query_as("select kind from events where kind like 'graph_%' order by id")
                .fetch_all(self.server.records_db().test_pool())
                .await
                .unwrap();
        events.into_iter().map(|(kind,)| kind).collect()
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(self.server.records_db().test_pool())
            .await
            .unwrap()
    }

    fn made_apps(&self) -> Vec<fake_graph::FakeApp> {
        self.fake
            .apps()
            .into_iter()
            .filter(|app| app.unique_name.is_some())
            .collect()
    }

    async fn tenant(&self, id: Uuid) -> Option<records::GraphTenant> {
        self.server.records_db().graph_tenant(id).await.unwrap()
    }

    /// No answer shown so far holds a client secret or a key id.
    fn assert_no_secrets_shown(&self) {
        let seen = self.seen.lock().unwrap().join("\n");
        for secret in self.fake.secrets_issued() {
            assert!(!seen.contains(&secret), "a secret was answered");
        }
        for app in self.fake.apps() {
            for (key_id, _, _) in &app.passwords {
                assert!(!seen.contains(key_id), "a key id was answered");
            }
        }
    }

    fn posts_to_permissions(&self) -> usize {
        self.fake
            .log()
            .iter()
            .filter(|entry| entry.method == "POST" && entry.path.ends_with("/permissions"))
            .count()
    }
}

// ---- grant access ---------------------------------------------------------------------------------

#[tokio::test]
async fn grant_makes_the_grant_and_approves() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let run = env.grant(tenant, env.sharepoint_admin()).await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["message"], GRANTED);
    // The page reads these, never the sentence: the flag and the sentence are pinned together.
    assert_eq!(run["library_approved"], true);
    assert_eq!(run["outcome"], "complete");
    assert_eq!(run["purpose"], "grant");
    let keys: Vec<&str> = run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["signed_in", "site", "grant", "approve"]);
    assert!(
        run["steps"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["state"] == "done")
    );

    let app = &env.made_apps()[0];
    assert!(
        env.fake
            .site_grants("team")
            .contains(&(app.app_id.clone(), "read".to_owned()))
    );
    assert_eq!(env.count("select count(*) from graph_libraries").await, 1);
    let kinds: Vec<String> = env
        .kinds()
        .await
        .into_iter()
        .filter(|k| k.starts_with("graph_site") || k.starts_with("graph_library"))
        .collect();
    assert_eq!(kinds, ["graph_site.granted", "graph_library.approved"]);
    // The connection did not change.
    assert!(!env.tenant(tenant).await.unwrap().check_pending);
}

#[tokio::test]
async fn grant_skips_an_existing_grant() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let first = env.grant(tenant, env.sharepoint_admin()).await;
    assert_eq!(first["state"], "done", "{first}");
    assert_eq!(env.posts_to_permissions(), 1);

    let again = env.grant(tenant, env.sharepoint_admin()).await;
    assert_eq!(again["state"], "done", "{again}");
    assert_eq!(again["message"], GRANTED);
    assert_eq!(env.posts_to_permissions(), 1, "the grant was made twice");
    assert_eq!(
        env.kinds()
            .await
            .iter()
            .filter(|k| *k == "graph_site.granted")
            .count(),
        1
    );
}

impl Env {
    async fn grant_access(&self, tenant: Uuid, access: &str) -> Value {
        self.run_as(
            json!({ "purpose": "grant", "tenant": tenant, "address": LIBRARY, "access": access }),
            self.sharepoint_admin(),
        )
        .await
    }

    /// The grants of the app on the site "team"; the fake has one of its own for another app.
    fn grants_of(&self, app_id: &str) -> Vec<(String, String)> {
        self.fake
            .site_grants("team")
            .into_iter()
            .filter(|(id, _)| id == app_id)
            .collect()
    }

    fn patches_to_permissions(&self) -> usize {
        self.fake
            .log()
            .iter()
            .filter(|entry| entry.method == "PATCH" && entry.path.contains("/permissions/"))
            .count()
    }

    async fn site_events(&self) -> Vec<(String, Value)> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "select kind, detail::text from events where kind like 'graph_site.%' order by id",
        )
        .fetch_all(self.server.records_db().test_pool())
        .await
        .unwrap();
        rows.into_iter()
            .map(|(kind, detail)| (kind, serde_json::from_str(&detail).unwrap()))
            .collect()
    }
}

#[tokio::test]
async fn grant_read_write_gives_write_role() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let run = env.grant_access(tenant, "read_write").await;
    assert_eq!(run["state"], "done", "{run}");
    let app = &env.made_apps()[0];
    assert_eq!(
        env.grants_of(&app.app_id),
        vec![(app.app_id.clone(), "write".to_owned())]
    );
    let events = env.site_events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, "graph_site.granted");
    assert_eq!(events[0].1["role"], "write");
    let stored: String = sqlx::query_scalar(
        "select site_role from graph_signin_runs order by started_at desc limit 1",
    )
    .fetch_one(env.server.records_db().test_pool())
    .await
    .unwrap();
    assert_eq!(stored, "write");
}

#[tokio::test]
async fn grant_read_write_raises_an_existing_read_grant() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let first = env.grant_access(tenant, "read").await;
    assert_eq!(first["state"], "done", "{first}");
    let app = &env.made_apps()[0];
    assert_eq!(
        env.grants_of(&app.app_id),
        vec![(app.app_id.clone(), "read".to_owned())]
    );
    let again = env.grant_access(tenant, "read_write").await;
    assert_eq!(again["state"], "done", "{again}");
    assert_eq!(
        env.grants_of(&app.app_id),
        vec![(app.app_id.clone(), "write".to_owned())]
    );
    assert_eq!(
        env.posts_to_permissions(),
        1,
        "raised by PATCH, not a second grant"
    );
    assert_eq!(env.patches_to_permissions(), 1);
    let events = env.site_events().await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1].0, "graph_site.raised");
    assert_eq!(events[1].1["role"], "write");
}

#[tokio::test]
async fn grant_read_never_lowers_write() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let first = env.grant_access(tenant, "read_write").await;
    assert_eq!(first["state"], "done", "{first}");
    let again = env.grant_access(tenant, "read").await;
    assert_eq!(again["state"], "done", "{again}");
    let app = &env.made_apps()[0];
    assert_eq!(
        env.grants_of(&app.app_id),
        vec![(app.app_id.clone(), "write".to_owned())]
    );
    assert_eq!(env.patches_to_permissions(), 0);
    assert_eq!(env.posts_to_permissions(), 1);
    // A write grant also satisfies a request for read and write: nothing is sent.
    let third = env.grant_access(tenant, "read_write").await;
    assert_eq!(third["state"], "done", "{third}");
    assert_eq!(env.patches_to_permissions(), 0);
    assert_eq!(env.site_events().await.len(), 1);
}

#[tokio::test]
async fn setup_with_read_write_grants_write() {
    let env = Env::new().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let run = env
        .run_as(
            json!({
                "purpose": "setup", "address": ADDRESS, "name": "Fake Org",
                "library": LIBRARY, "access": "read_write",
            }),
            env.person(vec![Role::GlobalAdmin], &["*"]),
        )
        .await;
    assert_eq!(run["state"], "done", "{run}");
    let app = &env.made_apps()[0];
    assert_eq!(
        env.grants_of(&app.app_id),
        vec![(app.app_id.clone(), "write".to_owned())]
    );
    let events = env.site_events().await;
    assert_eq!(events[0].1["role"], "write", "{events:?}");
}

#[tokio::test]
async fn unknown_access_is_invalid_request() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    for access in ["admin", "write", "", "READ"] {
        let (status, answer) = env
            .start(json!({
                "purpose": "grant", "tenant": tenant, "address": LIBRARY, "access": access,
            }))
            .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{access}: {answer}"
        );
        assert_eq!(answer["error"], "invalid_request");
    }
    let (status, _) = env
        .start(json!({
            "purpose": "setup", "address": ADDRESS, "access": "everything",
        }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // A renew takes no access.
    let (status, _) = env
        .start(json!({ "purpose": "renew", "tenant": tenant, "access": "read" }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn grant_refused_without_membership() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let outsider = env.person(vec![Role::SharePointAdmin], &["somewhere-else"]);
    let run = env.grant(tenant, outsider).await;
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["reason"], "not_administrator");
    assert_eq!(run["message"], NOT_A_MEMBER);
    assert_eq!(run["can_continue"], false);
    assert_eq!(env.count("select count(*) from graph_libraries").await, 0);
    let app = &env.made_apps()[0];
    assert!(
        !env.fake
            .site_grants("team")
            .iter()
            .any(|(id, _)| *id == app.app_id)
    );
}

#[tokio::test]
async fn grant_lag_within_and_beyond_bound() {
    // Within the bound.
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    env.fake.lag(LagOf::SiteGrant, Lag::Requests(2));
    let run = env.grant(tenant, env.sharepoint_admin()).await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["message"], GRANTED);
    assert_eq!(env.count("select count(*) from graph_libraries").await, 1);

    // Beyond it: granted, not approved.
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    env.fake
        .lag(LagOf::SiteGrant, Lag::For(Duration::from_millis(1500)));
    let run = env.grant(tenant, env.sharepoint_admin()).await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["message"], NOT_LET_IN);
    assert_eq!(run["library_approved"], false);
    assert_eq!(run["outcome"], "partial");
    assert_eq!(env.count("select count(*) from graph_libraries").await, 0);

    // After the lag ends, approving the library as before works.
    let started = Instant::now();
    loop {
        let (status, answer) = env
            .call(
                Method::POST,
                "/api/settings/microsoft365/libraries",
                Some(json!({ "tenant": tenant, "address": LIBRARY })),
            )
            .await;
        if status == StatusCode::OK {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "{answer}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(env.count("select count(*) from graph_libraries").await, 1);
}

#[tokio::test]
async fn grant_scopes_are_only_sites_full_control() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let run = env.grant(tenant, env.sharepoint_admin()).await;
    assert_eq!(run["state"], "done", "{run}");
    let asked = env.fake.authorize_requests();
    let last: Vec<&str> = asked.last().unwrap().scope.split_whitespace().collect();
    assert_eq!(last.len(), 3, "{last:?}");
    assert!(last.contains(&"profile"), "{last:?}");
    assert!(last.contains(&"openid"), "{last:?}");
    assert!(
        last.iter().any(|s| s.ends_with("/Sites.FullControl.All")),
        "{last:?}"
    );
    assert!(!last.iter().any(|s| s.contains("offline_access")));
}

#[tokio::test]
async fn grant_and_renew_use_the_browser_sign_in() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let callback = format!("{}/api/microsoft365/signin-callback", env.server.origin());
    for (body, scope) in [
        (
            json!({ "purpose": "grant", "tenant": tenant, "address": LIBRARY }),
            "Sites.FullControl.All",
        ),
        (
            json!({ "purpose": "renew", "tenant": tenant }),
            "Application.ReadWrite.All",
        ),
    ] {
        let (status, started) = env.start(body.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}: {started}");
        let keys: Vec<&String> = started.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["authorize_url", "expires_at", "run"], "{started}");
        let url = reqwest::Url::parse(started["authorize_url"].as_str().unwrap()).unwrap();
        let query: std::collections::HashMap<String, String> =
            url.query_pairs().into_owned().collect();
        assert_eq!(query["redirect_uri"], callback);
        assert_eq!(query["code_challenge_method"], "S256");
        assert!(query["scope"].ends_with(scope), "{query:?}");
        let person = if scope == "Sites.FullControl.All" {
            env.sharepoint_admin()
        } else {
            env.person(vec![Role::GlobalAdmin], &["*"])
        };
        env.sign_in(&started, person).await;
        let run = env
            .wait_until_finished(started["run"].as_str().unwrap())
            .await;
        assert_eq!(run["state"], "done", "{body}: {run}");
    }
    // Without an origin, or from an http address on the network, neither starts.
    for body in [
        json!({ "purpose": "grant", "tenant": tenant, "address": LIBRARY, "origin": "http://10.0.0.5:8787" }),
        json!({ "purpose": "renew", "tenant": tenant, "origin": "http://10.0.0.5:8787" }),
    ] {
        let (status, answer) = env.start(body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert_eq!(answer["error"], "origin_not_https");
    }
}

#[tokio::test]
async fn grant_is_refused_before_sign_in_when_it_cannot_work() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    let codes = env.count("select count(*) from graph_signin_runs").await;
    for (body, status, error) in [
        (
            json!({ "purpose": "grant", "tenant": Uuid::new_v4(), "address": LIBRARY }),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            json!({
                "purpose": "grant",
                "tenant": tenant,
                "address": "https://other.sharepoint.com/sites/x/Documents",
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "tenant_sign_in_failed",
        ),
        (
            json!({ "purpose": "grant", "tenant": tenant }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        ),
        (
            json!({ "purpose": "renew", "tenant": Uuid::new_v4() }),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
    ] {
        let (got, answer) = env.start(body.clone()).await;
        assert_eq!(got, status, "{body}: {answer}");
        assert_eq!(answer["error"], error, "{body}: {answer}");
    }
    assert_eq!(
        env.count("select count(*) from graph_signin_runs").await,
        codes
    );
}

// ---- renew the secret -----------------------------------------------------------------------------

#[tokio::test]
async fn renew_uses_new_and_removes_old() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    let before = env.tenant(tenant).await.unwrap();
    let state = env.server.app_state().await;
    let run = env.renew(tenant).await;
    assert_eq!(run["state"], "done", "{run}");
    assert!(
        run["message"].as_str().unwrap().starts_with("Renewed."),
        "{run}"
    );
    assert_eq!(run["outcome"], "complete");
    let keys: Vec<&str> = run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        [
            "signed_in",
            "app",
            "secret",
            "prove",
            "commit",
            "remove_old"
        ]
    );

    let after = env.tenant(tenant).await.unwrap();
    assert_ne!(after.secret, before.secret);
    assert_ne!(after.secret_key_id, before.secret_key_id);
    let apps = env.made_apps();
    let app = &apps[0];
    assert_eq!(app.passwords.len(), 1, "{:?}", app.passwords);
    assert_eq!(
        Some(app.passwords[0].0.as_str()),
        after.secret_key_id.as_deref()
    );
    let ends = Date::parse(
        &app.passwords[0].2[..10],
        &time::format_description::well_known::Iso8601::DATE,
    )
    .unwrap();
    assert_eq!(after.secret_expires, Some(ends));

    // The old store entry is gone and the new one is the one Microsoft made.
    let old = state
        .secret_store()
        .get(state.db(), before.secret, &secret_context(tenant))
        .await
        .ok()
        .flatten();
    assert!(old.is_none(), "the old secret is still stored");
    let kept = state
        .secret_store()
        .get(state.db(), after.secret, &secret_context(tenant))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        String::from_utf8(kept).unwrap(),
        env.fake.secrets_issued()[1]
    );
    assert_eq!(env.count("select count(*) from secrets").await, 1);

    // A forced app token works with the new secret.
    let (status, answer) = env.check(tenant).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ok"], true, "{answer}");

    let kinds: Vec<String> = env
        .kinds()
        .await
        .into_iter()
        .filter(|k| k.starts_with("graph_secret"))
        .collect();
    assert_eq!(kinds, ["graph_secret.renewed", "graph_secret.old_removed"]);
    env.assert_no_secrets_shown();
    // The scopes were only the application scope.
    let asked = env.fake.authorize_requests();
    let last = &asked.last().unwrap().scope;
    assert!(last.contains("Application.ReadWrite.All"), "{last}");
    assert!(!last.contains("Sites.FullControl.All"), "{last}");
}

#[tokio::test]
async fn renew_never_accepted_keeps_old() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    let before = env.tenant(tenant).await.unwrap();
    let secrets = env.count("select count(*) from secrets").await;
    env.fake.lag(LagOf::NewSecret, Lag::Forever);
    let run = env.renew(tenant).await;
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["reason"], "not_accepted");
    assert_eq!(run["message"], NOT_ACCEPTED);

    let after = env.tenant(tenant).await.unwrap();
    assert_eq!(after.secret, before.secret);
    assert_eq!(after.secret_key_id, before.secret_key_id);
    assert_eq!(after.secret_expires, before.secret_expires);
    let apps = env.made_apps();
    assert_eq!(apps[0].passwords.len(), 1);
    assert_eq!(
        Some(apps[0].passwords[0].0.as_str()),
        before.secret_key_id.as_deref()
    );
    // The new secret is forgotten, and the old one still works.
    assert_eq!(env.count("select count(*) from secrets").await, secrets);
    let (_, answer) = env.check(tenant).await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert!(
        !env.kinds()
            .await
            .iter()
            .any(|k| k.starts_with("graph_secret"))
    );
}

#[tokio::test]
async fn renew_hand_made_connection_is_left_to_microsoft_entra() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    // Made as if by hand: the row remembers nothing of a sign-in.
    sqlx::query(
        "update graph_tenants set set_up_by = 'manual', app_object_id = null, \
         app_sp_id = null, secret_key_id = null",
    )
    .execute(env.server.records_db().test_pool())
    .await
    .unwrap();
    let before = env.tenant(tenant).await.unwrap();
    let codes = env.count("select count(*) from graph_signin_runs").await;

    let (status, answer) = env
        .start(json!({ "purpose": "renew", "tenant": tenant }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "tenant_sign_in_failed");
    assert_eq!(answer["message"], HAND_MADE);
    assert_eq!(
        env.count("select count(*) from graph_signin_runs").await,
        codes,
        "no sign-in was asked for"
    );
    assert_eq!(
        env.count("select count(*) from graph_signin_runs where purpose = 'renew'")
            .await,
        0
    );

    let after = env.tenant(tenant).await.unwrap();
    assert_eq!(after.set_up_by, records::SetUpBy::Manual);
    assert_eq!(after.secret, before.secret);
    assert_eq!(
        env.made_apps()[0].passwords.len(),
        1,
        "the hand password stays"
    );
}

#[tokio::test]
async fn connection_removed_during_renew_cleans_up() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    // The new secret is accepted only after a while, so the run waits in `prove`.
    env.fake
        .lag(LagOf::NewSecret, Lag::For(Duration::from_millis(1500)));
    env.set_timing(SigninTiming {
        secret_bound: Duration::from_secs(30),
        secret_waits: vec![Duration::from_millis(40)],
        ..quick()
    })
    .await;
    let (status, started) = env
        .start(json!({ "purpose": "renew", "tenant": tenant }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let run = started["run"].as_str().unwrap().to_owned();
    env.sign_in(&started, env.person(vec![Role::GlobalAdmin], &["*"]))
        .await;
    let waited = Instant::now();
    loop {
        let (_, answer) = env.status(&run).await;
        if answer["step"] == "prove" && answer["state"] == "working" {
            assert_eq!(
                answer["message"],
                "Waiting for Microsoft to accept the new secret. This can take a few minutes."
            );
            break;
        }
        assert!(waited.elapsed() < Duration::from_secs(20), "{answer}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    // Another administrator removes the connection (it has no libraries).
    let (status, answer) = env
        .call(
            Method::DELETE,
            &format!("/api/settings/microsoft365/tenants/{tenant}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let run = env.wait_until_finished(&run).await;
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["reason"], "connection_removed");
    assert_eq!(run["message"], REMOVED_WHILE);
    assert!(env.tenant(tenant).await.is_none());
    // The new password is gone from Microsoft; the old one is not ShareCraft's to remove now.
    assert_eq!(env.made_apps()[0].passwords.len(), 1);
    assert_eq!(env.fake.secrets_issued().len(), 2);
    // No secret row from the run (or the removed connection) remains.
    assert_eq!(env.count("select count(*) from secrets").await, 0);
    assert!(
        !env.kinds()
            .await
            .iter()
            .any(|k| k.starts_with("graph_secret"))
    );
}

// ---- other front ends -----------------------------------------------------------------------------

#[tokio::test]
async fn second_front_end_rebuilds_after_renewal() {
    let env = Env::new().await;
    let drive = env.fake.add_drive("team", "Documents").unwrap();
    let tenant = env.connected_with(true).await;
    let state = env.server.app_state().await;

    // A second front end (its own clients) reads with the old secret.
    let second = Graphs::new().unwrap();
    let old = second.for_tenant(&state, tenant).await.unwrap();
    old.root(&drive).await.unwrap();
    assert!(!old.sign_in_refused());
    let same = second.for_tenant(&state, tenant).await.unwrap();
    assert!(Arc::ptr_eq(&old, &same), "the client is kept");

    // The first renews. The second's token goes, and the old secret is no longer accepted.
    let run = env.renew(tenant).await;
    assert_eq!(run["state"], "done", "{run}");
    env.fake.expire_tokens();
    let refused = old.root(&drive).await;
    assert!(
        matches!(refused, Err(server::graph::GraphError::Unauthorized)),
        "{refused:?}"
    );
    assert!(old.sign_in_refused());

    // It reads the row again and builds a new client, which reads the drive.
    let newer = second.for_tenant(&state, tenant).await.unwrap();
    assert!(!Arc::ptr_eq(&old, &newer));
    newer.root(&drive).await.unwrap();
    assert!(!newer.sign_in_refused());
    // And that one is kept.
    let kept = second.for_tenant(&state, tenant).await.unwrap();
    assert!(Arc::ptr_eq(&newer, &kept));
}

#[tokio::test]
async fn run_state_lives_in_the_row() {
    let env = Env::new().await;
    let (status, started) = env
        .start(json!({ "purpose": "setup", "address": ADDRESS, "name": "Fake Org" }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let run = started["run"].as_str().unwrap().to_owned();
    let id: Uuid = run.parse().unwrap();

    // A second front end sees the waiting run in the row, and the status answers from it.
    let row = env
        .server
        .records_db()
        .signin_run(id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, SigninState::Waiting);
    let (_, shown) = env.status(&run).await;
    assert_eq!(shown["state"], "waiting");
    assert_eq!(shown["message"], WAITING);

    // It cancels the run through the row alone; the task notices and forgets its sign-in, so a
    // later answer from Microsoft is the expired one and nothing is redeemed.
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let location = browser
        .get(started["authorize_url"].as_str().unwrap())
        .send()
        .await
        .unwrap()
        .headers()["location"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(env.server.records_db().cancel_signin_run(id).await.unwrap());
    tokio::time::sleep(Duration::from_millis(250)).await;
    let back = browser
        .get(&location)
        .header("Cookie", &env.admin.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(back.status(), StatusCode::BAD_REQUEST);
    let calls = env.fake.log().len();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(env.fake.log().len(), calls, "the task kept going");
    }
    let (_, shown) = env.status(&run).await;
    assert_eq!(shown["state"], "cancelled");

    // A run written by another front end, for another purpose, is shown by its steps.
    let other = Uuid::new_v4();
    env.server
        .records_db()
        .begin_signin_run(
            &NewSigninRun {
                id: other,
                purpose: SigninPurpose::Renew,
                started_by: env.admin.id,
                host: ADDRESS.to_owned(),
                connection: Uuid::new_v4(),
                name: "Elsewhere".to_owned(),
                library_address: None,
                continued_from: None,
                site_role: "read".to_owned(),
            },
            OffsetDateTime::now_utc() - time::Duration::minutes(30),
        )
        .await
        .unwrap();
    let (_, shown) = env.status(&other.to_string()).await;
    assert_eq!(shown["state"], "waiting");
    assert_eq!(shown["steps"].as_array().unwrap().len(), 6);
    let (status, _) = env
        .call(
            Method::DELETE,
            &format!("/api/settings/microsoft365/signins/{other}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn sync_survives_a_renewal_on_another_front_end() {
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

    // A connection typed by hand, its library approved and connected.
    let tenant = Uuid::new_v4();
    let config = fake.config();
    let send = |method: Method, path: String, body: Value| {
        let (server, admin) = (&server, &admin);
        async move {
            let response = server
                .http(Some(admin))
                .request(method, server.url(&path))
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status();
            let text = response.text().await.unwrap();
            (status, serde_json::from_str::<Value>(&text).unwrap())
        }
    };
    let (status, answer) = send(
        Method::PUT,
        format!("/api/settings/microsoft365/tenants/{tenant}"),
        json!({
            "name": "Fake Org",
            "address": ADDRESS,
            "client_id": config.client_id,
            "client_secret": config.secret,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, answer) = send(
        Method::POST,
        "/api/settings/microsoft365/libraries".to_owned(),
        json!({ "tenant": tenant, "address": LIBRARY }),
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

    let start = OffsetDateTime::now_utc();
    fake.add_file(&drive, &root, "a.txt", b"a").unwrap();
    sync_once(&state, library, start).await.unwrap().unwrap();

    // Another front end renews the secret: Microsoft knows the new one only, the connection's
    // row holds it, and this front end's client still has the old one.
    const NEW: &str = "the-renewed-secret-for-this-test";
    let db = server.records_db();
    let stored = state
        .secret_store()
        .put(state.db(), NEW.as_bytes(), &secret_context(tenant))
        .await
        .unwrap();
    fake.set_secret(NEW);
    fake.expire_tokens();
    db.renew_graph_secret(
        tenant,
        stored,
        "00000000-0000-4000-8000-000000000001",
        time::Date::from_calendar_date(2030, time::Month::January, 1).unwrap(),
    )
    .await
    .unwrap();

    fake.add_file(&drive, &root, "b.txt", b"b").unwrap();
    let report = sync_once(&state, library, start + time::Duration::seconds(1))
        .await
        .expect("the sync must not stop as not connected")
        .expect("the library changed");
    assert_eq!(report.added, 1);
    assert_eq!(
        db.source_of(library).await.unwrap().unwrap().1.state,
        records::SourceState::Ok
    );
}

// ---- cancels, and what a renewal leaves --------------------------------------------------------------

impl Env {
    /// Starts a run, signs in as `person`, and answers its id once it works on `step`.
    async fn start_until(&self, body: Value, person: Admin, step: &str) -> String {
        let (status, started) = self.start(body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let run = started["run"].as_str().unwrap().to_owned();
        self.sign_in(&started, person).await;
        let waited = Instant::now();
        loop {
            let (_, answer) = self.status(&run).await;
            if answer["step"] == step && answer["state"] == "working" {
                return run;
            }
            assert!(waited.elapsed() < Duration::from_secs(20), "{answer}");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    async fn cancel(&self, run: &str) {
        let (status, answer) = self
            .call(
                Method::DELETE,
                &format!("/api/settings/microsoft365/signins/{run}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }

    /// Turns a connection made by sign-in into one the row remembers nothing of.
    async fn forget_the_sign_in(&self) {
        sqlx::query(
            "update graph_tenants set set_up_by = 'manual', app_object_id = null, \
             app_sp_id = null, secret_key_id = null",
        )
        .execute(self.server.records_db().test_pool())
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn cancel_during_prove_keeps_the_old_secret() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    let before = env.tenant(tenant).await.unwrap();
    let secrets = env.count("select count(*) from secrets").await;
    env.fake.lag(LagOf::NewSecret, Lag::Forever);
    env.set_timing(SigninTiming {
        secret_bound: Duration::from_secs(60),
        secret_waits: vec![Duration::from_millis(40)],
        ..quick()
    })
    .await;
    let run = env
        .start_until(
            json!({ "purpose": "renew", "tenant": tenant }),
            env.person(vec![Role::GlobalAdmin], &["*"]),
            "prove",
        )
        .await;
    env.cancel(&run).await;
    // The task notices, and removes the new secret.
    let waited = Instant::now();
    while env.made_apps()[0].passwords.len() != 1 {
        assert!(
            waited.elapsed() < Duration::from_secs(10),
            "the new secret stayed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, answer) = env.status(&run).await;
    assert_eq!(answer["state"], "cancelled");
    assert_eq!(
        answer["message"],
        "The secret was not renewed. The old secret still works."
    );
    assert_eq!(answer["can_continue"], false);
    assert!(!answer["message"].as_str().unwrap().contains("Continue"));
    let after = env.tenant(tenant).await.unwrap();
    assert_eq!(
        (after.secret, after.secret_key_id.clone()),
        (before.secret, before.secret_key_id.clone())
    );
    assert_eq!(
        Some(env.made_apps()[0].passwords[0].0.as_str()),
        before.secret_key_id.as_deref()
    );
    assert_eq!(env.count("select count(*) from secrets").await, secrets);
}

#[tokio::test]
async fn cancel_after_the_commit_still_removes_the_old_key() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    let before = env.tenant(tenant).await.unwrap();
    // Removing the old key is slow (two failed tries first), so the cancel comes after the
    // commit and before the removal.
    env.fake.fail_directory(DirStep::RemovePassword, 500, 2);
    let (status, started) = env
        .start(json!({ "purpose": "renew", "tenant": tenant }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let run = started["run"].as_str().unwrap().to_owned();
    env.sign_in(&started, env.person(vec![Role::GlobalAdmin], &["*"]))
        .await;
    let waited = Instant::now();
    while !env
        .kinds()
        .await
        .contains(&"graph_secret.renewed".to_owned())
    {
        assert!(waited.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        env.made_apps()[0].passwords.len(),
        2,
        "the old key is still there"
    );
    env.cancel(&run).await;

    let waited = Instant::now();
    while env.made_apps()[0].passwords.len() != 1 {
        assert!(
            waited.elapsed() < Duration::from_secs(20),
            "the old key was not removed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let after = env.tenant(tenant).await.unwrap();
    assert_ne!(after.secret, before.secret);
    assert_eq!(
        Some(env.made_apps()[0].passwords[0].0.as_str()),
        after.secret_key_id.as_deref()
    );
    let waited = Instant::now();
    while !env
        .kinds()
        .await
        .contains(&"graph_secret.old_removed".to_owned())
    {
        assert!(waited.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (_, answer) = env.status(&run).await;
    assert_eq!(answer["state"], "cancelled");
    assert_eq!(
        answer["message"],
        "The secret was renewed. The new secret is in use."
    );
}

#[tokio::test]
async fn cancel_while_waiting_for_a_grant_says_it_was_made() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.fake.add_drive("team", "Documents").unwrap();
    env.fake.lag(LagOf::SiteGrant, Lag::Forever);
    env.set_timing(SigninTiming {
        grant_bound: Duration::from_secs(60),
        grant_waits: vec![Duration::from_millis(40)],
        ..quick()
    })
    .await;
    let run = env
        .start_until(
            json!({ "purpose": "grant", "tenant": tenant, "address": LIBRARY }),
            env.sharepoint_admin(),
            "approve",
        )
        .await;
    env.cancel(&run).await;
    let (_, answer) = env.status(&run).await;
    assert_eq!(
        answer["message"],
        "The site was granted, but the library was not approved. Choose Check again."
    );
    assert_eq!(answer["can_continue"], false);
}

#[tokio::test]
async fn grant_works_on_a_hand_made_connection() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    env.forget_the_sign_in().await;
    env.fake.add_drive("team", "Documents").unwrap();
    let run = env.grant(tenant, env.sharepoint_admin()).await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["message"], GRANTED);
    let after = env.tenant(tenant).await.unwrap();
    assert_eq!(after.set_up_by, records::SetUpBy::Manual);
    assert_eq!(env.count("select count(*) from graph_libraries").await, 1);
}

#[tokio::test]
async fn renew_without_a_recorded_old_key_leaves_the_old_secret() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    // The row knows the app but not which secret ShareCraft made.
    sqlx::query("update graph_tenants set secret_key_id = null")
        .execute(env.server.records_db().test_pool())
        .await
        .unwrap();
    let run = env.renew(tenant).await;
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(
        run["message"],
        "The new secret is in use. The old secret you made by hand is still in Microsoft \
         Entra. Delete it there when you are ready."
    );
    assert_eq!(run["outcome"], "partial");
    assert_eq!(run["library_approved"], false);
    assert_eq!(
        env.made_apps()[0].passwords.len(),
        2,
        "the old secret stays"
    );
    let (_, answer) = env.check(tenant).await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert!(
        !env.kinds()
            .await
            .contains(&"graph_secret.old_removed".to_owned())
    );
}

#[tokio::test]
async fn a_failed_old_key_removal_names_the_key_in_an_event() {
    let env = Env::new().await;
    let tenant = env.connected().await;
    let before = env.tenant(tenant).await.unwrap();
    env.fake.fail_directory(DirStep::RemovePassword, 500, 20);
    let run = env.renew(tenant).await;
    assert_eq!(run["state"], "done", "{run}");
    assert!(
        run["message"]
            .as_str()
            .unwrap()
            .contains("could not remove the old one"),
        "{run}"
    );
    assert_eq!(run["outcome"], "partial");
    let events: Vec<(Value,)> =
        sqlx::query_as("select detail from events where kind = 'graph_setup.secret_left'")
            .fetch_all(env.server.records_db().test_pool())
            .await
            .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].0["key_id"].as_str(),
        before.secret_key_id.as_deref()
    );
}

#[tokio::test]
async fn check_library_rebuilds_after_a_renewal_on_another_front_end() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
    let server = spawn_server_config_without_workers(|config| {
        config.graph_test_bases = Some(bases);
    })
    .await;
    let admin = server.admin("Ada Admin").await;
    let state = server.app_state().await;
    fake.add_drive("team", "Documents").unwrap();
    let tenant = Uuid::new_v4();
    let config = fake.config();
    let send = |method: Method, path: String, body: Option<Value>| {
        let (server, admin) = (&server, &admin);
        async move {
            let mut request = server.http(Some(admin)).request(method, server.url(&path));
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = request.send().await.unwrap();
            let status = response.status();
            let text = response.text().await.unwrap();
            (status, serde_json::from_str::<Value>(&text).unwrap())
        }
    };
    let (status, answer) = send(
        Method::PUT,
        format!("/api/settings/microsoft365/tenants/{tenant}"),
        Some(json!({
            "name": "Fake Org",
            "address": ADDRESS,
            "client_id": config.client_id,
            "client_secret": config.secret,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, answer) = send(
        Method::POST,
        "/api/settings/microsoft365/libraries".to_owned(),
        Some(json!({ "tenant": tenant, "address": LIBRARY })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let approval = answer["id"].as_str().unwrap().to_owned();
    let check = format!("/api/settings/microsoft365/libraries/{approval}/check");
    let (_, answer) = send(Method::POST, check.clone(), None).await;
    assert_eq!(answer["ok"], true, "{answer}");

    // Another front end renews the secret: the row holds the new one, Microsoft the new one
    // only, and this front end's cached client the old one.
    const NEW: &str = "the-renewed-secret-for-this-test";
    let stored = state
        .secret_store()
        .put(state.db(), NEW.as_bytes(), &secret_context(tenant))
        .await
        .unwrap();
    fake.set_secret(NEW);
    fake.expire_tokens();
    server
        .records_db()
        .renew_graph_secret(
            tenant,
            stored,
            "00000000-0000-4000-8000-000000000001",
            Date::from_calendar_date(2030, time::Month::January, 1).unwrap(),
        )
        .await
        .unwrap();

    let (status, answer) = send(Method::POST, check, None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ok"], true, "the client was not rebuilt: {answer}");
}
