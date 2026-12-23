//! The Microsoft sign-in settings: who may set them, what they refuse, that the client secret
//! never comes back, and what the sign-in page is told. The fake Entra stands in for Microsoft.
//! Every id and secret here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;
mod fake_entra;

use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_entra::FakeEntra;
use records::SecretId;
use reqwest::header::COOKIE;
use reqwest::{Method, StatusCode};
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
