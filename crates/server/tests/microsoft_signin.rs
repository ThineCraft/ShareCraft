//! Microsoft sign-in. The settings: who may set them, what they refuse, that the client secret
//! never comes back, and what the sign-in page is told. The flow: from `start` through Microsoft
//! to `callback`, with the test playing the browser. The fake Entra stands in for Microsoft.
//! Every id and secret here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;
mod fake_entra;

use collab_core::ids::UserId;
use common::{TestClient, TestServer, TestUser, new_doc, spawn_server_config_without_workers};
use fake_entra::{FakeEntra, Grant};
use protocol::RemovedReason;
use records::SecretId;
use reqwest::header::{
    CACHE_CONTROL, COOKIE, HeaderMap, LOCATION, ORIGIN, REFERRER_POLICY, SET_COOKIE,
};
use reqwest::{Method, StatusCode, Url};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

const TENANT: &str = "3a5b1c2d-0000-4000-8000-1234567890ab";
const UNKNOWN_TENANT: &str = "99999999-9999-4999-8999-999999999999";
const CLIENT: &str = "11111111-2222-4333-8444-55555555555a";
const SECRET: &str = "ms-client-secret-for-tests-41";
const SETTINGS: &str = "/api/settings/microsoft-signin";
const PUBLIC: &str = "/api/auth/microsoft";

struct Env {
    server: TestServer,
    fake: FakeEntra,
    admin: TestUser,
    member: TestUser,
}

impl Env {
    async fn new() -> Env {
        let fake = FakeEntra::start().await;
        let bases = fake.bases();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
        })
        .await;
        let admin = server.admin("Signin admin").await;
        let member = server.user("Signin member").await;
        Env {
            server,
            fake,
            admin,
            member,
        }
    }

    async fn call(
        &self,
        as_user: Option<&TestUser>,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .server
            .http(as_user)
            .request(method, self.server.url(path));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn get(&self) -> Value {
        let (status, answer) = self
            .call(Some(&self.admin), Method::GET, SETTINGS, None)
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    async fn put(&self, body: Value) -> (StatusCode, Value) {
        self.call(Some(&self.admin), Method::PUT, SETTINGS, Some(body))
            .await
    }

    async fn saved(&self, body: Value) -> Value {
        let (status, answer) = self.put(body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    async fn public(&self) -> Value {
        let (status, answer) = self.call(None, Method::GET, PUBLIC, None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    /// What the sign-in page is told when the browser holds the quiet-return cookie.
    async fn public_with_cookie(&self) -> Value {
        let response = self
            .server
            .http(None)
            .get(self.server.url(PUBLIC))
            .header(COOKIE, "other=1; sharecraft_ms=1")
            .send()
            .await
            .unwrap();
        response.json().await.unwrap()
    }

    async fn secret_id(&self) -> SecretId {
        self.server
            .records_db()
            .microsoft_signin_settings()
            .await
            .unwrap()
            .unwrap()
            .secret
            .unwrap()
    }
}

fn body(enabled: bool, secret: Option<&str>) -> Value {
    let mut body = json!({
        "enabled": enabled,
        "tenant_id": TENANT,
        "client_id": CLIENT,
        "session_hours": 12,
    });
    if let Some(secret) = secret {
        body["client_secret"] = json!(secret);
    }
    body
}

fn with(mut body: Value, name: &str, value: Value) -> Value {
    body[name] = value;
    body
}

fn day(from_now: i64) -> String {
    (OffsetDateTime::now_utc().date() + Duration::days(from_now)).to_string()
}

#[tokio::test]
async fn settings_are_for_administrators_only() {
    let env = Env::new().await;
    for (method, sent) in [
        (Method::GET, None),
        (Method::PUT, Some(body(true, Some(SECRET)))),
    ] {
        let (status, answer) = env
            .call(Some(&env.member), method.clone(), SETTINGS, sent.clone())
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
        let (status, answer) = env.call(None, method, SETTINGS, sent).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
    }
    assert_eq!(env.get().await["secret_saved"], json!(false));
}

#[tokio::test]
async fn off_until_tenant_client_and_secret_are_saved() {
    let env = Env::new().await;
    assert_eq!(
        env.public().await,
        json!({"enabled": false, "quiet": false})
    );
    let fresh = env.get().await;
    assert_eq!(fresh["enabled"], json!(false));
    assert_eq!(fresh["active"], json!(false));
    assert_eq!(fresh["tenant_id"], Value::Null);
    assert_eq!(fresh["client_id"], Value::Null);
    assert_eq!(fresh["secret_saved"], json!(false));
    assert_eq!(fresh["secret_expires"], Value::Null);
    assert_eq!(fresh["secret_expiring"], json!(false));
    assert_eq!(fresh["session_hours"], json!(12));
    assert_eq!(fresh["app_role"], json!("ShareCraft.User"));
    assert_eq!(fresh["last_outcome"], Value::Null);
    assert_eq!(fresh["last_outcome_at"], Value::Null);
    let redirect = fresh["redirect_uri"].as_str().unwrap();
    assert!(redirect.starts_with("http://localhost:"), "{redirect}");
    assert!(
        redirect.ends_with("/api/auth/microsoft/callback"),
        "{redirect}"
    );

    // Turning it on without a secret is refused, and nothing is saved.
    let (status, answer) = env.put(body(true, None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], json!("microsoft_signin_incomplete"));
    assert_eq!(env.get().await["tenant_id"], Value::Null);

    // Tenant and client alone.
    let answer = env.saved(body(false, None)).await;
    assert_eq!(answer["secret_saved"], json!(false));
    assert_eq!(answer["active"], json!(false));
    assert_eq!(env.public().await["enabled"], json!(false));
    let (status, _) = env.put(body(true, None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // A secret, still off.
    let answer = env.saved(body(false, Some(SECRET))).await;
    assert_eq!(answer["secret_saved"], json!(true));
    assert_eq!(answer["active"], json!(false));
    assert_eq!(env.public().await["enabled"], json!(false));
    assert_eq!(env.public_with_cookie().await["quiet"], json!(false));

    // On. The ids are stored in lower case.
    let upper = with(
        with(
            body(true, None),
            "tenant_id",
            json!(TENANT.to_ascii_uppercase()),
        ),
        "client_id",
        json!(CLIENT.to_ascii_uppercase()),
    );
    let answer = env.saved(upper).await;
    assert_eq!(answer["active"], json!(true));
    assert_eq!(answer["tenant_id"], json!(TENANT));
    assert_eq!(answer["client_id"], json!(CLIENT));
    assert_eq!(env.public().await, json!({"enabled": true, "quiet": false}));
    assert_eq!(
        env.public_with_cookie().await,
        json!({"enabled": true, "quiet": true})
    );
}

#[tokio::test]
async fn wrong_tenant_is_refused_and_nothing_saved() {
    let env = Env::new().await;
    env.saved(body(true, Some(SECRET))).await;
    let before = env.get().await;
    let secret = env.secret_id().await;
    env.fake.mark_unknown(UNKNOWN_TENANT);

    let wrong = with(
        body(true, Some("another-secret")),
        "tenant_id",
        json!(UNKNOWN_TENANT),
    );
    let (status, answer) = env.put(wrong).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(
        answer,
        json!({
            "error": "microsoft_signin_check_failed",
            "message": "Microsoft does not know that tenant ID. Check it in the Entra admin centre.",
        })
    );
    assert_eq!(env.get().await, before);
    assert_eq!(env.secret_id().await, secret);

    for name in ["tenant_id", "client_id"] {
        for bad in ["common", "organizations", "consumers", "", "not-a-guid"] {
            let (status, answer) = env.put(with(body(true, None), name, json!(bad))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name} {bad}: {answer}");
            assert_eq!(answer["error"], json!("invalid_request"));
        }
    }
    let long = "s".repeat(513);
    for bad in ["", long.as_str()] {
        let (status, _) = env.put(body(true, Some(bad))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (status, _) = env
        .put(with(body(true, None), "secret_expires", json!("soon")))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(env.get().await, before);
}

#[tokio::test]
async fn the_secret_never_comes_back() {
    let env = Env::new().await;
    let saved = env.saved(body(true, Some(SECRET))).await;
    let got = env.get().await;
    for answer in [&saved, &got, &env.public().await] {
        assert!(!answer.to_string().contains(SECRET), "{answer}");
    }
    assert_eq!(got["secret_saved"], json!(true));
    let events: Vec<(String,)> =
        sqlx::query_as("select detail::text from events where kind = 'settings.microsoft_signin'")
            .fetch_all(env.server.records_db().test_pool())
            .await
            .unwrap();
    assert_eq!(events.len(), 1);
    assert!(!events[0].0.contains(SECRET));
}

#[tokio::test]
async fn replacing_the_secret_forgets_the_old_one() {
    let env = Env::new().await;
    let db = env.server.records_db();
    env.saved(body(true, Some(SECRET))).await;
    let first = env.secret_id().await;

    // Saving without a secret keeps it.
    env.saved(body(true, None)).await;
    assert_eq!(env.secret_id().await, first);
    assert!(db.get_stored_secret(first).await.unwrap().is_some());

    env.saved(body(true, Some("second-secret-for-tests"))).await;
    let second = env.secret_id().await;
    assert_ne!(second, first);
    assert!(db.get_stored_secret(first).await.unwrap().is_none());
    assert!(db.get_stored_secret(second).await.unwrap().is_some());
}

#[tokio::test]
async fn turning_sign_in_off_saves_even_when_microsoft_does_not_answer() {
    let env = Env::new().await;
    env.saved(body(true, Some(SECRET))).await;
    env.fake.mark_unknown(TENANT);
    let (status, answer) = env.put(body(true, None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    let answer = env.saved(body(false, None)).await;
    assert_eq!(answer["enabled"], json!(false));
    assert_eq!(answer["secret_saved"], json!(true));
}

#[tokio::test]
async fn session_hours_out_of_range_is_refused() {
    let env = Env::new().await;
    for bad in [0_i64, 721, -1, 5_000_000_000] {
        let (status, answer) = env
            .put(with(body(false, None), "session_hours", json!(bad)))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {answer}");
        assert_eq!(answer["error"], json!("invalid_request"));
    }
    for good in [1, 720] {
        let answer = env
            .saved(with(body(false, None), "session_hours", json!(good)))
            .await;
        assert_eq!(answer["session_hours"], json!(good));
    }
}

#[tokio::test]
async fn a_secret_about_to_run_out_is_named_in_the_overview() {
    let env = Env::new().await;
    let overview = || async {
        let (status, answer) = env
            .call(Some(&env.admin), Method::GET, "/api/admin/overview", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer["microsoft_signin_secret"].clone()
    };
    assert_eq!(overview().await, Value::Null);

    let answer = env
        .saved(with(
            body(true, Some(SECRET)),
            "secret_expires",
            json!(day(31)),
        ))
        .await;
    assert_eq!(answer["secret_expires"], json!(day(31)));
    assert_eq!(answer["secret_expiring"], json!(false));
    assert_eq!(overview().await, Value::Null);

    for days in [30, -1] {
        let answer = env
            .saved(with(body(true, None), "secret_expires", json!(day(days))))
            .await;
        assert_eq!(answer["secret_expiring"], json!(true), "{days}");
        assert_eq!(overview().await, json!({ "expires": day(days) }));
    }
}

// ---- the sign-in flow ------------------------------------------------------------------------

const START: &str = "/api/auth/microsoft/start";
const CALLBACK: &str = "/api/auth/microsoft/callback";
const OID: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
const EMAIL: &str = "ann@contoso.test";
const BINDING: &str = "sharecraft_ms_signin";
const SESSION: &str = "sharecraft_session";

/// A redirect (or refusal) as the browser sees it.
struct Answer {
    status: StatusCode,
    location: String,
    cookies: Vec<String>,
    cache_control: String,
    referrer_policy: String,
    body: String,
}

impl Answer {
    async fn of(response: reqwest::Response) -> Answer {
        let status = response.status();
        let headers = response.headers().clone();
        let text = |name| {
            headers
                .get(name)
                .and_then(|value: &reqwest::header::HeaderValue| value.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        Answer {
            status,
            location: text(LOCATION),
            cookies: headers
                .get_all(SET_COOKIE)
                .iter()
                .map(|value| value.to_str().unwrap().to_owned())
                .collect(),
            cache_control: text(CACHE_CONTROL),
            referrer_policy: text(REFERRER_POLICY),
            body: response.text().await.unwrap(),
        }
    }

    /// The whole `Set-Cookie` of the cookie `name`.
    fn set(&self, name: &str) -> Option<&str> {
        let start = format!("{name}=");
        self.cookies
            .iter()
            .map(String::as_str)
            .find(|cookie| cookie.starts_with(&start))
    }

    /// The `Set-Cookie`s of sign-ins' binding cookies, one name per sign-in.
    fn bindings(&self) -> Vec<&str> {
        let start = format!("{BINDING}_");
        self.cookies
            .iter()
            .map(String::as_str)
            .filter(|cookie| cookie.starts_with(&start))
            .collect()
    }

    /// The one binding cookie, as `name=value`.
    fn binding(&self) -> String {
        let set = self.bindings();
        assert_eq!(set.len(), 1, "{:?}", self.cookies);
        set[0].split(';').next().unwrap().to_owned()
    }

    /// `name=value` as the browser would send it back.
    fn cookie(&self, name: &str) -> String {
        let set = self
            .set(name)
            .unwrap_or_else(|| panic!("no {name} cookie was set"));
        set.split(';').next().unwrap().to_owned()
    }

    fn assert_redirect(&self) {
        assert_eq!(self.status, StatusCode::FOUND, "{}", self.body);
        assert_eq!(self.cache_control, "no-store");
        assert_eq!(self.referrer_policy, "no-referrer");
    }
}

/// A sign-in that `start` has sent to Microsoft.
struct Flow {
    state: String,
    nonce: String,
    challenge: String,
    redirect_uri: String,
    /// The binding cookie, as `name=value`.
    binding: String,
    started: Answer,
}

/// A browser's navigation: no `Origin`, no followed redirects.
fn browser() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap()
}

impl Env {
    /// An environment with Microsoft sign-in on.
    async fn on() -> Env {
        let env = Env::new().await;
        env.fake.expect_client(CLIENT, SECRET);
        env.saved(body(true, Some(SECRET))).await;
        env
    }

    /// What Microsoft says of the person, for the sign-in that sent `nonce`.
    fn claims(&self, nonce: &str) -> Value {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let login = self.fake.bases().login;
        json!({
            "iss": format!("{login}{TENANT}/v2.0"),
            "aud": CLIENT,
            "exp": now + 3600,
            "nbf": now,
            "iat": now,
            "nonce": nonce,
            "oid": OID,
            "tid": TENANT,
            "roles": ["ShareCraft.User"],
            "email": EMAIL,
            "name": "Ann Example",
        })
    }

    async fn navigate(&self, path: &str, query: &[(&str, &str)], cookie: Option<&str>) -> Answer {
        let mut request = browser().get(self.server.url(path)).query(query);
        if let Some(cookie) = cookie {
            request = request.header(COOKIE, cookie);
        }
        Answer::of(request.send().await.unwrap()).await
    }

    async fn start(&self, query: &[(&str, &str)]) -> Flow {
        let started = self.navigate(START, query, None).await;
        started.assert_redirect();
        let url = Url::parse(&started.location)
            .unwrap_or_else(|_| panic!("not sent to Microsoft: {}", started.location));
        let parameter = |name: &str| {
            url.query_pairs()
                .find(|(found, _)| found == name)
                .map(|(_, value)| value.into_owned())
                .unwrap_or_else(|| panic!("no {name} in the authorize address"))
        };
        Flow {
            state: parameter("state"),
            nonce: parameter("nonce"),
            challenge: parameter("code_challenge"),
            redirect_uri: parameter("redirect_uri"),
            binding: started.binding(),
            started,
        }
    }

    /// Microsoft's side: a code worth a token of `claims` for this sign-in.
    fn grant(&self, flow: &Flow, code: &str, claims: Value) {
        self.fake.grant(
            code,
            Grant {
                claims,
                challenge: flow.challenge.clone(),
                redirect_uri: flow.redirect_uri.clone(),
            },
        );
    }

    async fn callback(&self, flow: &Flow, code: &str, cookie: Option<&str>) -> Answer {
        let query = [("code", code), ("state", flow.state.as_str())];
        let answer = self.navigate(CALLBACK, &query, cookie).await;
        answer.assert_redirect();
        answer
    }

    /// A whole sign-in from `start?...`, with the claims changed by `edit`.
    async fn sign_in_from(&self, query: &[(&str, &str)], edit: impl FnOnce(&mut Value)) -> Answer {
        let flow = self.start(query).await;
        let mut claims = self.claims(&flow.nonce);
        edit(&mut claims);
        self.grant(&flow, "a-code", claims);
        self.callback(&flow, "a-code", Some(&flow.binding)).await
    }

    async fn sign_in(&self, edit: impl FnOnce(&mut Value)) -> Answer {
        self.sign_in_from(&[], edit).await
    }

    /// `GET /api/me` with the session cookie of `answer`.
    async fn me(&self, answer: &Answer) -> Value {
        let response = self
            .server
            .http(None)
            .get(self.server.url("/api/me"))
            .header(COOKIE, answer.cookie(SESSION))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json().await.unwrap()
    }

    async fn microsoft_sessions(&self) -> i64 {
        sqlx::query_scalar("select count(*) from sessions where signed_in_with = 'microsoft'")
            .fetch_one(self.server.records_db().test_pool())
            .await
            .unwrap()
    }

    /// A callback for no sign-in anyone started.
    async fn junk_callback(&self) {
        let answer = self
            .navigate(CALLBACK, &[("code", "c"), ("state", "unknown")], None)
            .await;
        assert_eq!(answer.location, "/signin.html?microsoft=expired");
    }

    /// The details of the events of `kind`, once there are at least `count`.
    async fn events(&self, kind: &str, count: usize) -> Vec<Value> {
        let db = self.server.records_db();
        for _ in 0..200 {
            let rows: Vec<(String,)> =
                sqlx::query_as("select detail::text from events where kind = $1 order by at")
                    .bind(kind)
                    .fetch_all(db.test_pool())
                    .await
                    .unwrap();
            if rows.len() >= count {
                return rows
                    .iter()
                    .map(|(detail,)| serde_json::from_str(detail).unwrap())
                    .collect();
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("fewer than {count} {kind} events");
    }

    /// The answer is a refusal for `reason`: no session, an event and the noted outcome.
    async fn assert_refused(&self, answer: &Answer, reason: &str) {
        assert_eq!(
            answer.location,
            format!("/signin.html?microsoft={reason}&next=%2F")
        );
        assert!(answer.set(SESSION).is_none());
        // A refusal another quiet try would only repeat ends the quiet tries.
        if ["not_allowed", "account_exists", "disabled"].contains(&reason) {
            assert_eq!(
                answer.set("sharecraft_ms"),
                Some("sharecraft_ms=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0")
            );
        } else {
            assert!(answer.set("sharecraft_ms").is_none());
        }
        assert!(answer.bindings()[0].ends_with("Max-Age=0"));
        assert_eq!(
            self.events("sign_in.microsoft_refused", 1).await.pop(),
            Some(json!({ "reason": reason, "address": "127.0.0.1" }))
        );
        assert_eq!(self.get().await["last_outcome"], json!(reason));
    }
}

#[tokio::test]
async fn first_sign_in_lands_signed_in_on_next() {
    let env = Env::on().await;
    let flow = env.start(&[("next", "/sites/x?y=1")]).await;
    let authorize = &flow.started.location;
    let login = env.fake.bases().login;
    assert!(
        authorize.starts_with(&format!("{login}{TENANT}/oauth2/v2.0/authorize?")),
        "{authorize}"
    );
    assert!(!authorize.contains("prompt="), "{authorize}");
    assert!(!authorize.contains(SECRET), "{authorize}");
    let binding = flow.started.bindings()[0];
    let (name, _) = binding.split_once('=').unwrap();
    let suffix = name.strip_prefix("sharecraft_ms_signin_").unwrap();
    assert_eq!(suffix.len(), 16, "{name}");
    assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()), "{name}");
    assert!(!flow.state.contains(suffix), "{name}");
    assert!(
        binding.ends_with("; HttpOnly; SameSite=Lax; Path=/; Max-Age=600"),
        "{binding}"
    );

    env.grant(&flow, "a-code", env.claims(&flow.nonce));
    let answer = env.callback(&flow, "a-code", Some(&flow.binding)).await;
    assert_eq!(answer.location, "/sites/x?y=1");
    // Its own cookie, and no other, is cleared.
    assert_eq!(answer.binding(), format!("{name}="));
    assert!(answer.bindings()[0].ends_with("Max-Age=0"));
    assert_eq!(
        answer.set("sharecraft_ms"),
        Some("sharecraft_ms=1; HttpOnly; SameSite=Lax; Path=/; Max-Age=34560000")
    );
    let me = env.me(&answer).await;
    assert_eq!(me["email"], json!(EMAIL));
    assert_eq!(me["name"], json!("Ann Example"));
    assert_eq!(me["is_admin"], json!(false));
    assert_eq!(
        env.events("sign_in.microsoft", 1).await,
        vec![json!({ "account": "created" })]
    );
    assert_eq!(env.get().await["last_outcome"], json!("ok"));
}

#[tokio::test]
async fn session_lasts_the_configured_hours() {
    let env = Env::on().await;
    let answer = env.sign_in(|_| {}).await;
    let session = answer.set(SESSION).unwrap();
    assert!(session.ends_with("; Max-Age=43200"), "{session}");
    let seconds: i64 = sqlx::query_scalar(
        "select extract(epoch from expires_at - now())::bigint from sessions \
         where signed_in_with = 'microsoft'",
    )
    .fetch_one(env.server.records_db().test_pool())
    .await
    .unwrap();
    assert!((43_100..=43_200).contains(&seconds), "{seconds}");

    env.saved(with(body(true, None), "session_hours", json!(2)))
        .await;
    let answer = env.sign_in(|_| {}).await;
    let session = answer.set(SESSION).unwrap();
    assert!(session.ends_with("; Max-Age=7200"), "{session}");
}

#[tokio::test]
async fn not_assigned_role_missing_is_not_allowed() {
    let env = Env::on().await;
    let answer = env
        .sign_in(|claims| claims["roles"] = json!(["Other"]))
        .await;
    env.assert_refused(&answer, "not_allowed").await;
    assert_eq!(env.microsoft_sessions().await, 0);
}

#[tokio::test]
async fn guest_is_not_allowed() {
    let env = Env::on().await;
    let answer = env
        .sign_in(|claims| claims["idp"] = json!("https://sts.windows.net/elsewhere/"))
        .await;
    env.assert_refused(&answer, "not_allowed").await;
    assert_eq!(env.microsoft_sessions().await, 0);
}

#[tokio::test]
async fn a_token_that_fails_a_check_is_failed() {
    let env = Env::on().await;
    let answer = env.sign_in(|claims| claims["nonce"] = json!("other")).await;
    env.assert_refused(&answer, "failed").await;

    // A code Microsoft does not know, and an answer with neither code nor error.
    let flow = env.start(&[]).await;
    let answer = env.callback(&flow, "unknown", Some(&flow.binding)).await;
    assert_eq!(answer.location, "/signin.html?microsoft=failed&next=%2F");
    let flow = env.start(&[]).await;
    let query = [("state", flow.state.as_str())];
    let answer = env.navigate(CALLBACK, &query, Some(&flow.binding)).await;
    assert_eq!(answer.location, "/signin.html?microsoft=failed&next=%2F");
    assert_eq!(env.microsoft_sessions().await, 0);
}

#[tokio::test]
async fn sign_in_off_is_failed() {
    let env = Env::new().await;
    let answer = env.navigate(START, &[], None).await;
    answer.assert_redirect();
    assert_eq!(answer.location, "/signin.html?microsoft=failed");
    assert!(answer.cookies.is_empty());

    // Turned off while a person was at Microsoft.
    env.fake.expect_client(CLIENT, SECRET);
    env.saved(body(true, Some(SECRET))).await;
    let flow = env.start(&[]).await;
    env.grant(&flow, "a-code", env.claims(&flow.nonce));
    env.saved(body(false, None)).await;
    let answer = env.callback(&flow, "a-code", Some(&flow.binding)).await;
    assert_eq!(answer.location, "/signin.html?microsoft=failed&next=%2F");
    assert_eq!(env.microsoft_sessions().await, 0);
}

#[tokio::test]
async fn existing_email_gives_account_exists_then_mark_links() {
    let env = Env::on().await;
    let email = env.member.email.clone();
    let answer = env.sign_in(|claims| claims["email"] = json!(email)).await;
    env.assert_refused(&answer, "account_exists").await;

    env.server
        .records_db()
        .set_microsoft_connect_next(env.admin.id, env.member.id, true)
        .await
        .unwrap();
    let answer = env.sign_in(|claims| claims["email"] = json!(email)).await;
    assert_eq!(answer.location, "/");
    assert_eq!(
        env.me(&answer).await["id"],
        json!(env.member.id.0.to_string())
    );
    assert_eq!(
        env.events("sign_in.microsoft", 1).await,
        vec![json!({ "account": "linked" })]
    );
}

#[tokio::test]
async fn disabled_account_is_refused() {
    let env = Env::on().await;
    let answer = env.sign_in(|_| {}).await;
    let id = env.me(&answer).await["id"].as_str().unwrap().to_owned();
    let (status, body) = env
        .call(
            Some(&env.admin),
            Method::POST,
            &format!("/api/admin/users/{id}/disable"),
            None,
        )
        .await;
    assert!(status.is_success(), "{body}");
    let answer = env.sign_in(|_| {}).await;
    env.assert_refused(&answer, "disabled").await;
    assert_eq!(env.microsoft_sessions().await, 1);
}

#[tokio::test]
async fn a_callback_works_once() {
    let env = Env::on().await;
    let flow = env.start(&[]).await;
    env.grant(&flow, "a-code", env.claims(&flow.nonce));
    let first = env.callback(&flow, "a-code", Some(&flow.binding)).await;
    assert_eq!(first.location, "/");
    env.grant(&flow, "a-code", env.claims(&flow.nonce));
    let again = env.callback(&flow, "a-code", Some(&flow.binding)).await;
    assert_eq!(again.location, "/signin.html?microsoft=expired");
    assert!(again.set(SESSION).is_none());
    assert_eq!(env.microsoft_sessions().await, 1);
    env.me(&first).await;
}

#[tokio::test]
async fn missing_or_wrong_binding_cookie_is_expired() {
    let env = Env::on().await;
    let flow = env.start(&[]).await;
    env.grant(&flow, "a-code", env.claims(&flow.nonce));
    let answer = env.callback(&flow, "a-code", None).await;
    assert_eq!(answer.location, "/signin.html?microsoft=expired");
    // The sign-in was taken: the right cookie is too late.
    let answer = env.callback(&flow, "a-code", Some(&flow.binding)).await;
    assert_eq!(answer.location, "/signin.html?microsoft=expired");

    let other = env.start(&[]).await;
    let flow = env.start(&[]).await;
    env.grant(&flow, "a-code", env.claims(&flow.nonce));
    let answer = env.callback(&flow, "a-code", Some(&other.binding)).await;
    assert_eq!(answer.location, "/signin.html?microsoft=expired");
    assert_eq!(env.microsoft_sessions().await, 0);
}

#[tokio::test]
async fn expired_state_is_expired() {
    let env = Env::on().await;
    let flow = env.start(&[]).await;
    env.grant(&flow, "a-code", env.claims(&flow.nonce));
    sqlx::query("update microsoft_signins set expires_at = now() - interval '1 second'")
        .execute(env.server.records_db().test_pool())
        .await
        .unwrap();
    let answer = env.callback(&flow, "a-code", Some(&flow.binding)).await;
    assert_eq!(answer.location, "/signin.html?microsoft=expired");
    assert_eq!(env.microsoft_sessions().await, 0);
}

#[tokio::test]
async fn quiet_attempt_error_returns_quietly() {
    let env = Env::on().await;
    let refused = |quiet: bool| {
        let env = &env;
        async move {
            let mut query = vec![("next", "/sites/x")];
            if quiet {
                query.push(("prompt", "none"));
            }
            let flow = env.start(&query).await;
            assert_eq!(
                flow.started.location.contains("&prompt=none"),
                quiet,
                "{}",
                flow.started.location
            );
            let query = [
                ("error", "login_required"),
                ("error_description", "AADSTS50058: do-not-echo"),
                ("state", flow.state.as_str()),
            ];
            let answer = env.navigate(CALLBACK, &query, Some(&flow.binding)).await;
            answer.assert_redirect();
            assert!(!answer.body.contains("do-not-echo"));
            answer.location
        }
    };
    // One failure short of the address's limit: a quiet return that counted would reach it.
    for _ in 0..29 {
        env.junk_callback().await;
    }
    for _ in 0..3 {
        assert_eq!(
            refused(true).await,
            "/signin.html?microsoft=quiet&next=%2Fsites%2Fx"
        );
    }
    // Any other `prompt` is ignored. The address is not locked yet.
    let flow = env.start(&[("prompt", "login")]).await;
    assert!(!flow.started.location.contains("prompt="));
    assert_eq!(
        refused(false).await,
        "/signin.html?microsoft=failed&next=%2Fsites%2Fx"
    );
}

#[tokio::test]
async fn sign_out_clears_the_quiet_cookie() {
    let env = Env::on().await;
    let answer = env.sign_in(|_| {}).await;
    let response = env
        .server
        .http(None)
        .delete(env.server.url("/api/session"))
        .header(COOKIE, answer.cookie(SESSION))
        .send()
        .await
        .unwrap();
    let out = Answer::of(response).await;
    assert_eq!(out.status, StatusCode::NO_CONTENT);
    assert!(out.set(SESSION).unwrap().ends_with("Max-Age=0"));
    assert_eq!(
        out.set("sharecraft_ms"),
        Some("sharecraft_ms=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0")
    );
}

#[tokio::test]
async fn quiet_flag_follows_the_cookie() {
    let env = Env::on().await;
    let answer = env.sign_in(|_| {}).await;
    let told = env
        .navigate(PUBLIC, &[], Some(&answer.cookie("sharecraft_ms")))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&told.body).unwrap(),
        json!({"enabled": true, "quiet": true})
    );
    assert_eq!(env.public().await, json!({"enabled": true, "quiet": false}));
}

#[tokio::test]
async fn next_is_a_same_site_path_only() {
    let env = Env::on().await;
    let long = format!("/{}", "a".repeat(2048));
    for (next, lands) in [
        ("//evil.example", "/"),
        ("/\\evil.example", "/"),
        ("https://evil.example", "/"),
        ("/%2F%2Fevil", "/"),
        ("/%5Cevil", "/"),
        ("/a\u{7}", "/"),
        (long.as_str(), "/"),
        ("/sites/x?y=1", "/sites/x?y=1"),
        ("/sites/\u{17d}o \u{eb}", "/sites/%C5%BDo%20%C3%AB"),
    ] {
        let answer = env.sign_in_from(&[("next", next)], |_| {}).await;
        assert_eq!(answer.location, lands, "{next}");
    }
}

#[tokio::test]
async fn refused_callbacks_count_against_the_address() {
    let env = Env::on().await;
    for _ in 0..30 {
        env.junk_callback().await;
    }
    let answer = env.navigate(START, &[], None).await;
    answer.assert_redirect();
    assert_eq!(answer.location, "/signin.html?microsoft=failed");
    assert!(answer.cookies.is_empty());
    let answer = env
        .navigate(CALLBACK, &[("code", "c"), ("state", "unknown")], None)
        .await;
    assert_eq!(answer.location, "/signin.html?microsoft=failed");
    assert!(answer.bindings()[0].ends_with("Max-Age=0"));
    let locked = env.events("sign_in.locked", 1).await;
    assert_eq!(locked.len(), 1);
    assert_eq!(locked[0]["by"], json!("address"));
}

#[tokio::test]
async fn a_quiet_return_records_nothing() {
    let env = Env::on().await;
    env.sign_in(|_| {}).await;
    let before = env.get().await;
    assert_eq!(before["last_outcome"], json!("ok"));

    let flow = env.start(&[("prompt", "none")]).await;
    let query = [("error", "login_required"), ("state", flow.state.as_str())];
    let answer = env.navigate(CALLBACK, &query, Some(&flow.binding)).await;
    assert_eq!(answer.location, "/signin.html?microsoft=quiet&next=%2F");
    assert_eq!(env.get().await, before);

    // Events are written in the order sent: once a later refusal is there, an earlier one
    // would be too.
    let answer = env.sign_in(|claims| claims["roles"] = json!([])).await;
    assert_eq!(
        answer.location,
        "/signin.html?microsoft=not_allowed&next=%2F"
    );
    let refused = env.events("sign_in.microsoft_refused", 1).await;
    assert_eq!(
        refused,
        vec![json!({ "reason": "not_allowed", "address": "127.0.0.1" })]
    );
}

#[tokio::test]
async fn a_callback_for_no_sign_in_leaves_the_last_outcome() {
    let env = Env::on().await;
    env.sign_in(|_| {}).await;
    env.junk_callback().await;
    let answer = env.navigate(CALLBACK, &[("code", "c")], None).await;
    assert_eq!(answer.location, "/signin.html?microsoft=expired");
    assert_eq!(env.get().await["last_outcome"], json!("ok"));
    let expired = json!({ "reason": "expired", "address": "127.0.0.1" });
    assert_eq!(
        env.events("sign_in.microsoft_refused", 2).await,
        vec![expired.clone(), expired]
    );
}

#[tokio::test]
async fn a_refused_quiet_start_returns_quietly() {
    let quietly = [("next", "/sites/x"), ("prompt", "none")];
    let quiet = "/signin.html?microsoft=quiet&next=%2Fsites%2Fx";
    let refused = |answer: Answer| {
        answer.assert_redirect();
        assert!(answer.cookies.is_empty());
        answer.location
    };

    // Not active.
    let env = Env::new().await;
    assert_eq!(refused(env.navigate(START, &quietly, None).await), quiet);

    // Over the budget of starts, which quiet ones use too.
    let env = Env::on().await;
    for _ in 0..300 {
        env.start(&quietly).await;
    }
    assert_eq!(refused(env.navigate(START, &quietly, None).await), quiet);
    assert_eq!(
        refused(env.navigate(START, &[], None).await),
        "/signin.html?microsoft=busy"
    );

    // Throttled for its failures.
    let env = Env::on().await;
    for _ in 0..30 {
        env.junk_callback().await;
    }
    assert_eq!(refused(env.navigate(START, &quietly, None).await), quiet);
}

/// Production mode behind a proxy on this computer, which says who the client is.
#[tokio::test]
async fn starts_are_limited_per_address() {
    const PUBLIC_URL: &str = "https://share.example.com";
    let fake = FakeEntra::start().await;
    let bases = fake.bases();
    let server = spawn_server_config_without_workers(|config| {
        config.graph_test_bases = Some(bases);
        config.deployment =
            server::deployment::Deployment::production_for_tests(PUBLIC_URL, "127.0.0.1").unwrap();
    })
    .await;
    // The browser at `address`, as the proxy passes it on.
    let from = |address: &str, cookie: Option<&str>| {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        headers.insert("x-forwarded-host", "share.example.com".parse().unwrap());
        headers.insert("x-forwarded-for", address.parse().unwrap());
        headers.insert(ORIGIN, PUBLIC_URL.parse().unwrap());
        if let Some(cookie) = cookie {
            headers.insert(COOKIE, cookie.parse().unwrap());
        }
        reqwest::Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap()
    };
    let (signed_in, ..) = server
        .sign_in_through(
            "Signin admin",
            true,
            &from("203.0.113.1", None),
            &server.url("/api/session"),
        )
        .await;
    let admin = Answer::of(signed_in)
        .await
        .cookie("__Host-sharecraft_session");
    let saved = from("203.0.113.1", Some(&admin))
        .put(server.url(SETTINGS))
        .json(&body(true, Some(SECRET)))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);

    let start = async |address: &str| {
        let response = from(address, None)
            .get(server.url(START))
            .send()
            .await
            .unwrap();
        let answer = Answer::of(response).await;
        answer.assert_redirect();
        answer.location
    };
    let rows = async || -> i64 {
        sqlx::query_scalar("select count(*) from microsoft_signins")
            .fetch_one(server.records_db().test_pool())
            .await
            .unwrap()
    };
    for _ in 0..300 {
        assert!(start("203.0.113.5").await.starts_with("http://127.0.0.1:"));
    }
    // One address holds 20 waiting sign-ins, however many it starts.
    assert_eq!(rows().await, 20);
    assert_eq!(start("203.0.113.5").await, "/signin.html?microsoft=busy");
    assert_eq!(rows().await, 20);
    assert!(start("203.0.113.6").await.starts_with("http://127.0.0.1:"));
    assert_eq!(rows().await, 21);
}

#[tokio::test]
async fn an_address_keeps_its_own_twenty_newest_sign_ins() {
    let env = Env::on().await;
    let first = env.start(&[]).await;
    for _ in 0..19 {
        env.start(&[]).await;
    }
    let last = env.start(&[]).await;
    let rows: i64 = sqlx::query_scalar("select count(*) from microsoft_signins")
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap();
    assert_eq!(rows, 20);
    env.grant(&first, "a-code", env.claims(&first.nonce));
    let answer = env.callback(&first, "a-code", Some(&first.binding)).await;
    assert_eq!(answer.location, "/signin.html?microsoft=expired");
    env.grant(&last, "b-code", env.claims(&last.nonce));
    let answer = env.callback(&last, "b-code", Some(&last.binding)).await;
    assert_eq!(answer.location, "/");
}

#[tokio::test]
async fn several_tabs_restoring_at_once_all_sign_in() {
    let env = Env::on().await;
    let mut flows = Vec::new();
    for _ in 0..4 {
        flows.push(env.start(&[("prompt", "none")]).await);
    }
    // One browser: it holds all four cookies, and drops each as its callback clears it.
    let mut held: Vec<String> = flows.iter().map(|flow| flow.binding.clone()).collect();
    for index in [1, 3, 0, 2] {
        let flow = &flows[index];
        let code = format!("code-{index}");
        env.grant(flow, &code, env.claims(&flow.nonce));
        let answer = env.callback(flow, &code, Some(&held.join("; "))).await;
        assert_eq!(answer.location, "/", "{index}");
        let cleared = answer.binding();
        held.retain(|cookie| !cookie.starts_with(&cleared));
        assert!(!held.contains(&flow.binding), "{cleared}");
    }
    assert!(held.is_empty(), "{held:?}");
    assert_eq!(env.microsoft_sessions().await, 4);
}

#[tokio::test]
async fn a_quiet_return_without_its_binding_records_nothing() {
    let env = Env::on().await;
    env.sign_in(|_| {}).await;
    let before = env.get().await;
    // One failure short of the address's limit: one that counted would reach it.
    for _ in 0..29 {
        env.junk_callback().await;
    }
    env.events("sign_in.microsoft_refused", 29).await;
    let other = env.start(&[("prompt", "none")]).await;
    for cookie in [None, Some(other.binding.as_str())] {
        let flow = env.start(&[("prompt", "none")]).await;
        let answer = env.callback(&flow, "a-code", cookie).await;
        assert_eq!(answer.location, "/signin.html?microsoft=quiet");
        assert!(answer.set(SESSION).is_none());
    }
    assert_eq!(env.get().await, before);
    // Not locked, and the next refusal is the thirtieth.
    env.junk_callback().await;
    assert_eq!(env.events("sign_in.microsoft_refused", 30).await.len(), 30);
}

#[tokio::test]
async fn a_cross_site_request_starts_nothing() {
    let env = Env::on().await;
    let start = async |site: &str, query: &[(&str, &str)]| {
        let response = browser()
            .get(env.server.url(START))
            .query(query)
            .header("sec-fetch-site", site)
            .send()
            .await
            .unwrap();
        let answer = Answer::of(response).await;
        answer.assert_redirect();
        answer
    };
    let refused = start("cross-site", &[]).await;
    assert_eq!(refused.location, "/signin.html?microsoft=failed");
    assert!(refused.cookies.is_empty());
    let refused = start("cross-site", &[("next", "/sites/x"), ("prompt", "none")]).await;
    assert_eq!(
        refused.location,
        "/signin.html?microsoft=quiet&next=%2Fsites%2Fx"
    );
    assert!(refused.cookies.is_empty());
    let rows = async || -> i64 {
        sqlx::query_scalar("select count(*) from microsoft_signins")
            .fetch_one(env.server.records_db().test_pool())
            .await
            .unwrap()
    };
    assert_eq!(rows().await, 0);
    for site in ["same-origin", "same-site", "none"] {
        let started = start(site, &[]).await;
        assert_eq!(started.bindings().len(), 1, "{site}: {}", started.location);
    }
    assert_eq!(rows().await, 3);
}

const SECRETS_FILE: &str = "SHARECRAFT_TEST_SECRETS_FILE";
const DONE: &str = "secrets scenario done";

/// Runs [`secrets_scenario`] in a child process of this test binary, so the server's log lines
/// are captured, and looks in everything the child wrote for each secret it used.
#[test]
fn no_secret_in_any_answer_event_or_log() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("secrets.txt");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "secrets_scenario",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(SECRETS_FILE, &list)
        .output()
        .unwrap();
    let mut written = String::from_utf8_lossy(&output.stdout).into_owned();
    written.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(
        output.status.success() && written.contains(DONE),
        "the scenario failed:\n{written}"
    );
    let secrets = std::fs::read_to_string(list).unwrap();
    assert!(secrets.lines().count() >= 6, "too few secrets listed");
    for secret in secrets.lines() {
        assert!(!written.contains(secret), "a secret is in the output");
    }
}

/// Sign-ins that succeed and fail. Run only by [`no_secret_in_any_answer_event_or_log`].
#[tokio::test]
#[ignore = "run in a child process by no_secret_in_any_answer_event_or_log"]
async fn secrets_scenario() {
    let env = Env::on().await;
    let mut answers = Vec::new();
    let mut secrets = vec![SECRET.to_owned()];
    // The state and nonce go to Microsoft in the address, and nowhere else.
    let mut sent = Vec::new();
    for (code, role) in [
        ("code-that-works-71", "ShareCraft.User"),
        ("code-refused-72", "Other"),
    ] {
        let flow = env.start(&[]).await;
        let mut claims = env.claims(&flow.nonce);
        claims["roles"] = json!([role]);
        env.grant(&flow, code, claims);
        let answer = env.callback(&flow, code, Some(&flow.binding)).await;
        secrets.push(code.to_owned());
        secrets.push(flow.binding.split_once('=').unwrap().1.to_owned());
        sent.extend([flow.state, flow.nonce]);
        answers.push(flow.started);
        answers.push(answer);
    }
    // A code Microsoft refuses.
    let flow = env.start(&[]).await;
    answers.push(
        env.callback(&flow, "code-unknown-73", Some(&flow.binding))
            .await,
    );
    secrets.push("code-unknown-73".to_owned());
    secrets.extend(env.fake.seen());
    sent.extend([flow.state, flow.nonce]);

    env.events("sign_in.microsoft_refused", 2).await;
    let events: Vec<(String,)> = sqlx::query_as("select detail::text from events")
        .fetch_all(env.server.records_db().test_pool())
        .await
        .unwrap();
    for secret in &secrets {
        assert!(!secret.is_empty());
        for answer in &answers {
            // The binding value is in its own cookie, and nowhere else.
            assert!(!answer.body.contains(secret), "in a body");
            assert!(!answer.location.contains(secret), "in a Location");
        }
        for (detail,) in &events {
            assert!(!detail.contains(secret), "in an event");
        }
    }
    for value in &sent {
        assert!(!value.is_empty());
        for (detail,) in &events {
            assert!(!detail.contains(value), "a state or nonce in an event");
        }
    }
    // The parent looks for all of them in the log.
    secrets.extend(sent);
    std::fs::write(std::env::var(SECRETS_FILE).unwrap(), secrets.join("\n")).unwrap();
    println!("{DONE}");
}

// ---- the people page -------------------------------------------------------------------------

impl Env {
    /// The row of `id` in `GET /api/admin/users`.
    async fn person(&self, id: &str) -> Value {
        let (status, answer) = self
            .call(Some(&self.admin), Method::GET, "/api/admin/users", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!(id))
            .unwrap_or_else(|| panic!("no such person: {answer}"))
            .clone()
    }

    async fn connect_next(
        &self,
        as_user: Option<&TestUser>,
        id: &str,
        on: bool,
    ) -> (StatusCode, Value) {
        let path = format!("/api/admin/users/{id}/microsoft/connect-next");
        self.call(as_user, Method::PUT, &path, Some(json!({ "on": on })))
            .await
    }

    async fn unlink(&self, as_user: Option<&TestUser>, id: &str) -> (StatusCode, Value) {
        let path = format!("/api/admin/users/{id}/microsoft");
        self.call(as_user, Method::DELETE, &path, None).await
    }
}

#[tokio::test]
async fn people_list_shows_microsoft_state_and_password() {
    let env = Env::on().await;
    let answer = env.sign_in(|_| {}).await;
    let linked = env.me(&answer).await["id"].as_str().unwrap().to_owned();
    let member = env.member.id.0.to_string();
    let (status, body) = env.connect_next(Some(&env.admin), &member, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    for (id, microsoft, has_password) in [
        (linked, json!("linked"), false),
        (member.clone(), json!("connect_next"), true),
        (env.admin.id.0.to_string(), Value::Null, true),
    ] {
        let row = env.person(&id).await;
        assert_eq!(row["microsoft"], microsoft, "{row}");
        assert_eq!(row["has_password"], json!(has_password), "{row}");
    }

    let (status, body) = env.connect_next(Some(&env.admin), &member, false).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(env.person(&member).await["microsoft"], Value::Null);
}

#[tokio::test]
async fn connect_next_and_remove_need_an_administrator() {
    let env = Env::on().await;
    let answer = env.sign_in(|_| {}).await;
    let linked = env.me(&answer).await["id"].as_str().unwrap().to_owned();
    for (as_user, refused) in [
        (Some(&env.member), StatusCode::FORBIDDEN),
        (None, StatusCode::UNAUTHORIZED),
    ] {
        let (status, body) = env.connect_next(as_user, &linked, true).await;
        assert_eq!(status, refused, "{body}");
        let (status, body) = env.unlink(as_user, &linked).await;
        assert_eq!(status, refused, "{body}");
    }
    assert_eq!(env.person(&linked).await["microsoft"], json!("linked"));
    env.me(&answer).await;
}

#[tokio::test]
async fn remove_without_link_is_404() {
    let env = Env::new().await;
    let nobody = "00000000-0000-4000-8000-000000000000";
    for id in [env.member.id.0.to_string(), nobody.to_owned()] {
        let (status, body) = env.unlink(Some(&env.admin), &id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    let (status, body) = env.connect_next(Some(&env.admin), nobody, true).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn removing_the_link_closes_what_its_sessions_have_open() {
    let env = Env::on().await;
    let answer = env.sign_in(|_| {}).await;
    let me = env.me(&answer).await;
    let linked = TestUser {
        id: UserId(me["id"].as_str().unwrap().parse().unwrap()),
        email: EMAIL.to_owned(),
        cookie: answer.cookie(SESSION),
    };
    let doc = new_doc();
    env.server.give_access(doc, &linked).await;
    let mut open = TestClient::connect_as(&env.server, doc, &linked).await;

    let id = linked.id.0.to_string();
    let (status, body) = env.unlink(Some(&env.admin), &id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    open.wait_closed().await;
    assert_eq!(open.removed, Some(RemovedReason::SignedOut));
    assert_eq!(env.person(&id).await["microsoft"], Value::Null);
}

#[tokio::test]
async fn connect_next_on_a_linked_account_is_refused() {
    let env = Env::on().await;
    let answer = env.sign_in(|_| {}).await;
    let linked = env.me(&answer).await["id"].as_str().unwrap().to_owned();
    let (status, body) = env.connect_next(Some(&env.admin), &linked, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "microsoft_already_linked");
    assert_eq!(env.person(&linked).await["microsoft"], json!("linked"));
}

#[tokio::test]
async fn removing_your_own_link_without_a_password_is_refused() {
    let env = Env::on().await;
    let answer = env.sign_in(|_| {}).await;
    let id = env.me(&answer).await["id"].as_str().unwrap().to_owned();
    let me = TestUser {
        id: UserId(id.parse().unwrap()),
        email: EMAIL.to_owned(),
        cookie: answer.cookie(SESSION),
    };
    env.server
        .records_db()
        .set_admin(env.admin.id, me.id, true)
        .await
        .unwrap();

    let (status, body) = env.unlink(Some(&me), &id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "microsoft_only_sign_in");
    assert_eq!(
        body["message"],
        "You have no password, so removing your own Microsoft link would lock you out. Give your account a password first."
    );
    assert_eq!(env.person(&id).await["microsoft"], json!("linked"));
    env.me(&answer).await;

    // Another administrator may still remove it.
    let (status, body) = env.unlink(Some(&env.admin), &id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// The `Set-Cookie`s of `DELETE /api/admin/users/{id}/microsoft` by `as_user`, which works.
async fn unlink_cookies(env: &Env, as_user: &TestUser, id: UserId) -> Vec<String> {
    let path = format!("/api/admin/users/{}/microsoft", id.0);
    let response = env
        .server
        .http(Some(as_user))
        .delete(env.server.url(&path))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .map(|value| value.to_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn removing_your_own_link_ends_the_quiet_return() {
    let env = Env::on().await;
    for (user, oid) in [
        (&env.admin, OID),
        (&env.member, "00000000-0000-4000-8000-0000000000bb"),
    ] {
        let id = user.id.0.to_string();
        let (status, body) = env.connect_next(Some(&env.admin), &id, true).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        env.sign_in(|claims| {
            claims["email"] = json!(user.email);
            claims["oid"] = json!(oid);
        })
        .await;
        assert_eq!(env.person(&id).await["microsoft"], json!("linked"));
    }

    // Removing someone else's link leaves this browser's cookie alone.
    let other = unlink_cookies(&env, &env.admin, env.member.id).await;
    assert!(other.is_empty(), "{other:?}");
    let own = unlink_cookies(&env, &env.admin, env.admin.id).await;
    assert_eq!(own.len(), 1, "{own:?}");
    assert!(own[0].starts_with("sharecraft_ms=;"), "{own:?}");
    assert!(own[0].ends_with("Max-Age=0"), "{own:?}");
}
