//! DriveCraft's way in (design 5.1, 5.2): a one-time code exchanged for the key of one PC, the
//! key as the only caller `/api/sync/` accepts, the switch that turns sync off, and the first
//! routes: `server`, `keys`, `me` and `libraries`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::NodeId;
use common::{Site, TestUser, spawn_server, spawn_server_config};
use records::{NewSource, SourceKind, SourceMode, pkce_challenge};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const REDIRECT: &str = "http://127.0.0.1:50321/";

/// Sends one request as DriveCraft does: no cookie, no `Origin`, the key as a bearer token when
/// there is one.
async fn sync(
    site: &Site,
    method: Method,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = reqwest::Client::builder()
        .timeout(common::TIMEOUT)
        .build()
        .unwrap()
        .request(method, site.url(path));
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    answer(request.send().await.unwrap()).await
}

/// Sends one request as the browser does, with `user`'s cookie and `Origin`.
async fn browser(
    site: &Site,
    user: &TestUser,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = site.http(Some(user)).request(method, site.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    answer(request.send().await.unwrap()).await
}

async fn answer(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let text = response.text().await.unwrap();
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    (status, body)
}

/// A one-time code for `user`'s PC `device`, and the verifier that goes with it.
async fn code_for(site: &Site, user: &TestUser, device: &str) -> (String, String) {
    let verifier = format!("verifier-{}", Uuid::new_v4().simple());
    let code = site
        .records_db()
        .add_device_code(user.id, device, &pkce_challenge(&verifier), REDIRECT)
        .await
        .unwrap();
    (code, verifier)
}

/// Signs `user`'s PC `device` in: the key, and the key's id.
async fn key_for(site: &Site, user: &TestUser, device: &str) -> (String, Uuid) {
    let (code, verifier) = code_for(site, user, device).await;
    let (status, body) = sync(
        site,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (
        body["key"].as_str().unwrap().to_owned(),
        body["id"].as_str().unwrap().parse().unwrap(),
    )
}

#[tokio::test]
async fn code_redeems_once_with_the_right_verifier() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;

    // A wrong verifier is refused, and spends the code: a guess cannot be followed by another.
    let (code, verifier) = code_for(&server, &ann, "Ann's laptop").await;
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": "not-the-verifier" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_code");
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // The right verifier gives the key once.
    let (code, verifier) = code_for(&server, &ann, "Ann's laptop").await;
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let key = body["key"].as_str().unwrap();
    assert!(key.starts_with("scd_"), "{key}");
    let (status, me) = sync(&server, Method::GET, "/api/sync/v1/me", Some(key), None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A code nobody made.
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": "scc_nothing", "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_code");

    // Only hashes are stored: neither the key nor the code is in the database.
    let stored: i64 = sqlx::query_scalar(
        "select (select count(*) from device_keys where key_hash = convert_to($1, 'UTF8')) \
              + (select count(*) from device_codes where code_hash = convert_to($2, 'UTF8'))",
    )
    .bind(key)
    .bind(&code)
    .fetch_one(server.records_db().test_pool())
    .await
    .unwrap();
    assert_eq!(stored, 0);

    // Adding the PC was recorded, with its name.
    let events = server
        .records_db()
        .events_of_kind("device.added")
        .await
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.subject == Some(ann.id) && e.detail["device"] == "Ann's laptop"),
        "{events:?}"
    );
}

#[tokio::test]
async fn code_expires_after_two_minutes() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let pool = server.records_db().test_pool().clone();

    let (code, verifier) = code_for(&server, &ann, "Late PC").await;
    sqlx::query("update device_codes set created_at = now() - interval '121 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_code");

    // A code a little under two minutes old still works.
    let (code, verifier) = code_for(&server, &ann, "On time PC").await;
    sqlx::query(
        "update device_codes set created_at = now() - interval '110 seconds' \
         where used_at is null",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn only_a_loopback_redirect_makes_a_code() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    for good in [
        "http://127.0.0.1:50321/",
        "http://127.0.0.1/",
        "http://[::1]:8080/callback?x=1",
    ] {
        assert!(records::is_loopback_redirect(good), "{good}");
    }
    for bad in [
        "https://127.0.0.1:50321/",
        "http://localhost:50321/",
        "http://127.0.0.1.evil.test/",
        "http://127.0.0.1@evil.test/",
        "http://evil.test/",
        "http://127.0.0.1:99999/",
        "http://127.0.0.1:/",
        "http://10.0.0.5:8080/",
        "ftp://127.0.0.1/",
        "http://127.0.0.1\\@evil.test/",
        "",
    ] {
        assert!(!records::is_loopback_redirect(bad), "{bad}");
        let made = server
            .records_db()
            .add_device_code(ann.id, "PC", &pkce_challenge("v"), bad)
            .await;
        assert!(made.is_err(), "{bad}");
    }
}

#[tokio::test]
async fn key_works_only_on_sync_paths() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;

    let (status, me) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    for path in [
        "/api/sites",
        "/api/me",
        "/api/docs/00000000-0000-0000-0000-000000000000",
    ] {
        let (status, body) = sync(&server, Method::GET, path, Some(&key), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} {body}");
        assert_eq!(body["error"], "not_signed_in", "{path}");
    }
    // The upload routes take a device key too (design 5.4): the key is accepted there, and the
    // session it asks for is not there.
    let (status, body) = sync(
        &server,
        Method::GET,
        "/api/uploads/00000000-0000-0000-0000-000000000000",
        Some(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Not as a cookie either.
    let response = server
        .http(None)
        .get(server.url("/api/sites"))
        .header("Cookie", format!("sharecraft_session={key}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cookie_refused_on_sync_paths() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    for path in ["/api/sync/v1/me", "/api/sync/v1/libraries"] {
        let (status, body) = browser(&server, &ann, Method::GET, path, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} {body}");
        assert_eq!(body["error"], "not_signed_in");
    }
    // The cookie does not help a bad or absent key.
    let response = server
        .http(Some(&ann))
        .get(server.url("/api/sync/v1/me"))
        .bearer_auth("scd_not-a-key")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// `/api/sync/` is exempt from the `Origin` check, because only a bearer key opens its routes.
/// So no route of it may take the session cookie: every route the router lists, called with a
/// valid cookie and the site's `Origin` and no key, is refused (the list is kept by hand, and a count of the router's `.route(` calls fails the test when a route is added) (the two that need no sign-in
/// answer without one, and do not read the cookie).
#[tokio::test]
async fn no_sync_route_accepts_the_session_cookie() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    // The routes are listed by hand below; this fails when one is added to the router (or taken
    // away) without the list being looked at.
    let router = include_str!("../src/api/sync.rs");
    let declared = router.matches(".route(").count();
    assert_eq!(
        declared, 14,
        "a route was added to api/sync.rs: add it to the list below"
    );
    let id = "00000000-0000-0000-0000-000000000001";
    let routes = [
        (Method::GET, "/me".to_owned()),
        (Method::DELETE, "/keys/current".to_owned()),
        (Method::GET, "/libraries".to_owned()),
        (Method::GET, format!("/libraries/{id}/changes")),
        (Method::GET, format!("/libraries/{id}/items/{id}")),
        (Method::PATCH, format!("/libraries/{id}/items/{id}")),
        (Method::DELETE, format!("/libraries/{id}/items/{id}")),
        (Method::POST, format!("/libraries/{id}/items/{id}/folders")),
        (
            Method::POST,
            format!("/libraries/{id}/items/{id}/room-pass"),
        ),
        (Method::POST, format!("/runs/{id}/end")),
        (Method::POST, format!("/libraries/{id}/permissions")),
        (Method::GET, format!("/libraries/{id}/items/{id}/children")),
        (
            Method::GET,
            format!("/libraries/{id}/items/{id}/child?name=x"),
        ),
        (Method::GET, format!("/libraries/{id}/items/{id}/content")),
    ];
    for (method, tail) in routes {
        let path = format!("/api/sync/v1{tail}");
        let body = (method != Method::GET).then(|| json!({ "name": "x", "version": "1" }));
        let (status, answer) = browser(&server, &ann, method.clone(), &path, body).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}: {answer}"
        );
    }
}

/// The other three query routes (`changes`, `children`, `DELETE ?version`) take only optional
/// text, which any query string satisfies, so they have no rejection to answer.
#[tokio::test]
async fn a_query_that_does_not_parse_answers_json() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let id = "00000000-0000-0000-0000-000000000001";
    for path in [
        "/api/sync/v1/libraries?after=not-an-id".to_owned(),
        format!("/api/sync/v1/libraries/{id}/items/{id}/child"),
    ] {
        let (status, body) = sync(&server, Method::GET, &path, Some(&key), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {body}");
        assert_eq!(body["error"], "bad_request", "{path} {body}");
    }
}

const OWN_KEY: &str = "/api/sync/v1/keys/current";

#[tokio::test]
async fn device_removes_its_own_key() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (status, body) = sync(&server, Method::DELETE, OWN_KEY, Some(&key), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test]
async fn own_removal_leaves_other_computers() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (a, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (b, b_id) = key_for(&server, &ann, "Ann's desktop").await;
    let (status, body) = sync(&server, Method::DELETE, OWN_KEY, Some(&a), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&b), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = browser(&server, &ann, Method::GET, "/api/me/devices", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body.as_array().unwrap();
    assert_eq!(listed.len(), 1, "{body}");
    assert_eq!(listed[0]["id"], b_id.to_string());
}

#[tokio::test]
async fn removed_key_refused_for_uploads() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (status, body) = sync(&server, Method::DELETE, OWN_KEY, Some(&key), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let id = "00000000-0000-0000-0000-000000000001";
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/uploads",
        Some(&key),
        Some(json!({ "parent": id, "name": "x.txt", "size": 1, "sha256": "0".repeat(64) })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test]
async fn removing_own_key_twice() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (status, _) = sync(&server, Method::DELETE, OWN_KEY, Some(&key), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = sync(&server, Method::DELETE, OWN_KEY, Some(&key), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test]
async fn own_removal_works_while_sync_is_off() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let root = server.admin("root").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (status, body) = browser(
        &server,
        &root,
        Method::PUT,
        "/api/settings/sharing",
        Some(json!({ "desktop_sync": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Everything else is refused, but a computer can still take its own key away.
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = sync(&server, Method::DELETE, OWN_KEY, Some(&key), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = browser(&server, &ann, Method::GET, "/api/me/devices", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.as_array().unwrap().is_empty(), "{body}");
    // A key that is not valid is still 401, not 403, while sync is off.
    let (status, body) = sync(&server, Method::DELETE, OWN_KEY, Some("nonsense"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test]
async fn own_removal_not_paced() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    // Spend the key's whole burst (and more) at once.
    let url = server.url("/api/sync/v1/me");
    let client = reqwest::Client::new();
    let mut sent = tokio::task::JoinSet::new();
    for _ in 0..400 {
        let (url, key, client) = (url.clone(), key.clone(), client.clone());
        sent.spawn(async move {
            client
                .get(url)
                .bearer_auth(key)
                .timeout(common::TIMEOUT)
                .send()
                .await
                .unwrap()
                .status()
        });
    }
    let mut refused = 0;
    while let Some(status) = sent.join_next().await {
        if status.unwrap() == StatusCode::TOO_MANY_REQUESTS {
            refused += 1;
        }
    }
    assert!(refused >= 1, "the key was not held back: {refused}");
    let (status, body) = sync(&server, Method::DELETE, OWN_KEY, Some(&key), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

#[tokio::test]
async fn own_removal_is_logged() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (status, _) = sync(&server, Method::DELETE, OWN_KEY, Some(&key), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let events = server
        .records_db()
        .events_of_kind("device.removed")
        .await
        .unwrap();
    assert!(
        events.iter().any(|e| e.actor == Some(ann.id)
            && e.subject == Some(ann.id)
            && e.detail["device"] == "Ann's laptop"),
        "{events:?}"
    );
}

#[tokio::test]
async fn removed_key_refused() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let db = server.records_db();
    let (key, id) = key_for(&server, &ann, "Ann's laptop").await;
    let (other, _) = key_for(&server, &ann, "Ann's desktop").await;
    assert_eq!(db.device_keys_of(ann.id).await.unwrap().len(), 2);

    // Nobody else can remove it.
    assert!(!db.remove_device_key(bob.id, id).await.unwrap());
    let (status, _) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK);

    assert!(db.remove_device_key(ann.id, id).await.unwrap());
    assert!(!db.remove_device_key(ann.id, id).await.unwrap());
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    // The PC's other key is untouched.
    let (status, _) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&other), None).await;
    assert_eq!(status, StatusCode::OK);
    let left = db.device_keys_of(ann.id).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].device, "Ann's desktop");

    let events = db.events_of_kind("device.removed").await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.subject == Some(ann.id) && e.detail["device"] == "Ann's laptop"),
        "{events:?}"
    );
}

#[tokio::test]
async fn disabled_account_key_follows_the_account() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let ann = server.user("ann").await;
    let db = server.records_db();
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (status, _) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK);

    db.set_disabled(root.id, ann.id, true).await.unwrap();
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "not_signed_in");
    // No new key either, with a code made before the account was disabled.
    let (code, verifier) = code_for(&server, &ann, "Another PC").await;
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    db.set_disabled(root.id, ann.id, false).await.unwrap();
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn key_expires_after_90_days_unused_and_use_extends_it() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let db = server.records_db();
    let (kept, _) = key_for(&server, &ann, "Used PC").await;
    let (idle, _) = key_for(&server, &ann, "Idle PC").await;
    let now = OffsetDateTime::now_utc();

    // 89 days on it still works, and that use moves the expiry to 89 + 90 days.
    assert!(
        db.device_key(&kept, now + Duration::days(89))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        db.device_key(&kept, now + Duration::days(170))
            .await
            .unwrap()
            .is_some()
    );
    // The one nobody used is over at 91 days.
    assert!(
        db.device_key(&idle, now + Duration::days(91))
            .await
            .unwrap()
            .is_none()
    );

    // Over HTTP: an expiry in the past is a refusal.
    let (status, _) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&kept), None).await;
    assert_eq!(status, StatusCode::OK);
    sqlx::query("update device_keys set expires_at = now() - interval '1 second'")
        .execute(db.test_pool())
        .await
        .unwrap();
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&kept), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(db.device_keys_of(ann.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn sync_off_refuses_all_but_server() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (code, verifier) = code_for(&server, &ann, "Another PC").await;
    let root = server.admin("root").await;

    // Unset means on.
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/server", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "ShareCraft");
    assert_eq!(body["versions"], json!(["v1"]));
    assert_eq!(body["sync"], true);
    assert_eq!(body["connect"], "/connect-device");

    let set = |on: bool| {
        let server = &server;
        let root = &root;
        async move {
            let (status, body) = browser(
                server,
                root,
                Method::PUT,
                "/api/settings/sharing",
                Some(json!({ "desktop_sync": on })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["desktop_sync"], on);
        }
    };
    set(false).await;
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/server", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sync"], false);
    for path in ["/api/sync/v1/me", "/api/sync/v1/libraries"] {
        let (status, body) = sync(&server, Method::GET, path, Some(&key), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path} {body}");
        assert_eq!(body["error"], "sync_off");
    }
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "sync_off");

    set(true).await;
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The code was not spent while sync was off.
    let (status, body) = sync(
        &server,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn setting_off_then_on() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let put = |body: Value| {
        browser(
            &server,
            &root,
            Method::PUT,
            "/api/settings/sharing",
            Some(body),
        )
    };

    // Unset reads as on.
    let (status, body) = browser(&server, &root, Method::GET, "/api/settings/sharing", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["desktop_sync"], true);

    // Only a JSON boolean is stored.
    for bad in [json!("false"), json!(0), json!(1), json!([]), json!({})] {
        let (status, body) = put(json!({ "desktop_sync": bad })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad} {body}");
        assert_eq!(body["error"], "invalid_request");
    }
    let (status, _) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK);

    // Someone who is not an administrator cannot change it.
    let (status, _) = browser(
        &server,
        &ann,
        Method::PUT,
        "/api/settings/sharing",
        Some(json!({ "desktop_sync": false })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = put(json!({ "desktop_sync": false })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["desktop_sync"], false);
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "sync_off");
    // Stored as a boolean, whatever the caller sent.
    let stored = server.records_db().setting("desktop_sync").await.unwrap();
    assert_eq!(stored, Some(json!(false)));

    // On again: the same key works, nobody was signed out.
    let (status, body) = put(json!({ "desktop_sync": true })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["desktop_sync"], true);
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn burst_over_100_gets_429_with_retry_after() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (other, _) = key_for(&server, &ann, "Ann's desktop").await;

    // 400 at once: the first 100 are the key's burst; the bucket refills at 20 a second, so
    // all of these can be served only if they take 15 seconds, which they do not. (The exact
    // rates are tested without a clock in `server::sync`.)
    let url = server.url("/api/sync/v1/me");
    let client = reqwest::Client::new();
    let mut sent = tokio::task::JoinSet::new();
    for _ in 0..400 {
        let (url, key, client) = (url.clone(), key.clone(), client.clone());
        sent.spawn(async move {
            client
                .get(url)
                .bearer_auth(key)
                .timeout(common::TIMEOUT)
                .send()
                .await
                .unwrap()
        });
    }
    let (mut served, mut refused) = (0, 0);
    while let Some(response) = sent.join_next().await {
        let response = response.unwrap();
        match response.status() {
            StatusCode::OK => served += 1,
            StatusCode::TOO_MANY_REQUESTS => {
                refused += 1;
                let wait: u64 = response
                    .headers()
                    .get("retry-after")
                    .expect("Retry-After")
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(wait >= 1);
                let body: Value = response.json().await.unwrap();
                assert_eq!(body["error"], "too_many_requests", "{body}");
            }
            other => panic!("unexpected {other}"),
        }
    }
    assert!(served >= 100, "served {served}");
    assert!(refused >= 1, "refused {refused}");

    // The pacing is the key's own: another PC of the same person is not held back.
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&other), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A PC that waits as told is served again.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn using_a_key_is_written_once_a_minute() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let db = server.records_db();
    let (key, id) = key_for(&server, &ann, "Ann's laptop").await;
    let now = OffsetDateTime::now_utc();

    db.device_key(&key, now).await.unwrap().unwrap();
    let written = |db: &records::Db| {
        let pool = db.test_pool().clone();
        async move {
            sqlx::query_as::<_, (OffsetDateTime, OffsetDateTime)>(
                "select last_used_at, expires_at from device_keys where id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let first = written(&db).await;

    // Ten seconds on, the key is checked and works, and nothing is written.
    let found = db
        .device_key(&key, now + Duration::seconds(10))
        .await
        .unwrap();
    assert!(found.is_some());
    assert_eq!(written(&db).await, first);

    // Over a minute on, the use is written, and the expiry moves with it.
    db.device_key(&key, now + Duration::seconds(90))
        .await
        .unwrap()
        .unwrap();
    let second = written(&db).await;
    assert!(
        second.0 > first.0 && second.1 > first.1,
        "{first:?} {second:?}"
    );
}

/// Every kind of call a computer makes moves its "Last used" on. The server has no clock to
/// move, so the last use is put back five minutes before each call, and the Computers list
/// (`GET /api/me/devices`, as the person) must show the call's time to the minute, and must not
/// be cached by the browser.
#[tokio::test]
async fn last_used_moves_on_for_every_kind_of_call() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (key, id) = key_for(&server, &ann, "Ann's laptop").await;
    let pool = server.records_db().test_pool().clone();
    let zero = "00000000-0000-0000-0000-000000000001";
    let calls = [
        (
            Method::GET,
            "/api/sync/v1/me".to_owned(),
            None,
            StatusCode::OK,
        ),
        (
            Method::GET,
            "/api/sync/v1/libraries".to_owned(),
            None,
            StatusCode::OK,
        ),
        (
            Method::GET,
            format!("/api/sync/v1/libraries/{zero}/changes"),
            None,
            StatusCode::NOT_FOUND,
        ),
        (
            Method::GET,
            format!("/api/sync/v1/libraries/{zero}/items/{zero}/content"),
            None,
            StatusCode::NOT_FOUND,
        ),
        (
            Method::POST,
            "/api/uploads".to_owned(),
            Some(json!({ "parent": zero, "name": "x.txt", "size": 1, "sha256": "0".repeat(64) })),
            StatusCode::NOT_FOUND,
        ),
    ];
    for (method, path, body, expected) in calls {
        sqlx::query(
            "update device_keys set last_used_at = now() - interval '5 minutes' where id = $1",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        let before = OffsetDateTime::now_utc();
        let (status, answer) = sync(&server, method.clone(), &path, Some(&key), body).await;
        assert_eq!(status, expected, "{method} {path}: {answer}");

        let response = server
            .http(Some(&ann))
            .get(server.url("/api/me/devices"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["cache-control"],
            "no-store",
            "{method} {path}"
        );
        let listed: Value = response.json().await.unwrap();
        let mine = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == id.to_string())
            .expect("the PC is listed");
        let shown = mine["last_used_at"].as_str().unwrap();
        let shown =
            OffsetDateTime::parse(shown, &time::format_description::well_known::Rfc3339).unwrap();
        assert!(
            shown >= before - Duration::seconds(1) && shown <= OffsetDateTime::now_utc(),
            "{method} {path}: last used {shown}, call at {before}"
        );
    }
}

#[tokio::test]
async fn me_names_the_person_and_their_groups() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let ann = server.user("ann").await;
    let db = server.records_db();
    let group = db.create_group(root.id, "Designers").await.unwrap();
    db.add_member(root.id, group.id, ann.id).await.unwrap();
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;

    let (status, me) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["id"], ann.id.0.to_string());
    assert_eq!(me["name"], "ann");
    assert_eq!(me["email"], ann.email);
    assert_eq!(
        me["groups"],
        json!([{ "id": group.id.0.to_string(), "name": "Designers" }])
    );
}

/// What `POST /api/devices/codes` takes, for `redirect`.
fn code_request(redirect: &str) -> Value {
    json!({
        "redirect": redirect,
        "challenge": pkce_challenge("a-verifier"),
        "device": "Ann's laptop",
        "state": "s t&a=te",
    })
}

#[tokio::test]
async fn codes_refuse_non_loopback_redirects() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    for bad in [
        "https://evil.example/",
        "http://192.168.1.2/",
        "http://localhost.evil/",
        "http://127.0.0.1.evil.test/",
        "http://127.0.0.1@evil.test/",
        "",
    ] {
        let (status, body) = browser(
            &server,
            &ann,
            Method::POST,
            "/api/devices/codes",
            Some(code_request(bad)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad} {body}");
        assert_eq!(body["error"], "invalid_redirect", "{bad}");
    }
    // Nothing was made for any of them.
    let made: i64 = sqlx::query_scalar("select count(*) from device_codes")
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    assert_eq!(made, 0);

    for good in ["http://127.0.0.1:53111/", "http://[::1]:53111/"] {
        let (status, body) = browser(
            &server,
            &ann,
            Method::POST,
            "/api/devices/codes",
            Some(code_request(good)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{good} {body}");
        let location = body["location"].as_str().unwrap();
        let rest = location.strip_prefix(good).unwrap();
        // The state is returned as given, percent-encoded; the code is the one-time code.
        let rest = rest.strip_prefix('?').unwrap();
        let (code, state) = rest.split_once("&state=").unwrap();
        assert!(code.starts_with("code=scc_"), "{location}");
        assert_eq!(state, "s%20t%26a%3Dte", "{location}");
        // And the code works for the verifier it was asked for.
        let (status, keys) = sync(
            &server,
            Method::POST,
            "/api/sync/v1/keys",
            None,
            Some(json!({ "code": &code["code=".len()..], "verifier": "a-verifier" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{keys}");
    }

    // A redirect that already has a query gets the code added to it.
    let (status, body) = browser(
        &server,
        &ann,
        Method::POST,
        "/api/devices/codes",
        Some(code_request("http://127.0.0.1:53111/cb?x=1")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["location"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:53111/cb?x=1&code=scc_"),
        "{body}"
    );

    // A missing name or challenge is a plain bad request.
    let mut nameless = code_request(REDIRECT);
    nameless["device"] = json!("  ");
    let (status, body) = browser(
        &server,
        &ann,
        Method::POST,
        "/api/devices/codes",
        Some(nameless),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn codes_need_same_origin() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let post = |origin: Option<&'static str>, cookie: bool| {
        let mut request = reqwest::Client::new()
            .post(server.url("/api/devices/codes"))
            .json(&code_request(REDIRECT));
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        if cookie {
            request = request.header("Cookie", ann.cookie.clone());
        }
        request
    };
    // No Origin at all, and another site's Origin, are refused before anything is made.
    for origin in [None, Some("https://evil.example")] {
        let response = post(origin, true).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin:?}");
    }
    let made: i64 = sqlx::query_scalar("select count(*) from device_codes")
        .fetch_one(server.records_db().test_pool())
        .await
        .unwrap();
    assert_eq!(made, 0);
    // Same origin but no session: not signed in.
    let own = server.origin();
    let response = reqwest::Client::new()
        .post(server.url("/api/devices/codes"))
        .header("Origin", own)
        .json(&code_request(REDIRECT))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    // A device key is not a session: it cannot ask for a code either.
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let response = reqwest::Client::new()
        .post(server.url("/api/devices/codes"))
        .header("Origin", server.origin())
        .bearer_auth(key)
        .json(&code_request(REDIRECT))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn connect_page_is_served_at_its_advertised_address() {
    let server = spawn_server_config(|c| {
        c.web_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web");
    })
    .await;
    let (_, body) = sync(&server, Method::GET, "/api/sync/v1/server", None, None).await;
    let address = body["connect"].as_str().unwrap();
    let response = reqwest::Client::new()
        .get(server.url(&format!(
            "{address}?redirect=http://127.0.0.1:53111/&challenge=c&state=s&device=PC"
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response.headers()["content-type"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(content_type.starts_with("text/html"), "{content_type}");
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(response.text().await.unwrap().contains("connect-device.js"));
}

#[tokio::test]
async fn person_lists_and_removes_own_devices() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (laptop_key, laptop) = key_for(&server, &ann, "Ann's laptop").await;
    let (_, desktop) = key_for(&server, &ann, "Ann's desktop").await;
    let (_, bobs) = key_for(&server, &bob, "Bob's PC").await;
    // Using the laptop's key gives it a last-used time; the desktop's is still empty.
    let (status, _) = sync(
        &server,
        Method::GET,
        "/api/sync/v1/me",
        Some(&laptop_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = browser(&server, &ann, Method::GET, "/api/me/devices", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body.as_array().unwrap();
    assert_eq!(listed.len(), 2, "{body}");
    assert_eq!(listed[0]["id"], laptop.to_string());
    assert_eq!(listed[0]["device"], "Ann's laptop");
    assert!(listed[0]["created_at"].is_string(), "{body}");
    assert!(listed[0]["last_used_at"].is_string(), "{body}");
    assert_eq!(listed[1]["id"], desktop.to_string());
    assert_eq!(listed[1]["last_used_at"], Value::Null);
    // Never the key, or its hash.
    assert!(!body.to_string().contains("scd_"), "{body}");
    assert!(!body.to_string().contains("Bob's PC"), "{body}");

    // Nobody removes another person's PC through their own list: it is simply not there.
    let (status, body) = browser(
        &server,
        &ann,
        Method::DELETE,
        &format!("/api/me/devices/{bobs}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        server
            .records_db()
            .device_keys_of(bob.id)
            .await
            .unwrap()
            .len(),
        1
    );

    let (status, body) = browser(
        &server,
        &ann,
        Method::DELETE,
        &format!("/api/me/devices/{laptop}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = sync(
        &server,
        Method::GET,
        "/api/sync/v1/me",
        Some(&laptop_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = browser(
        &server,
        &ann,
        Method::DELETE,
        &format!("/api/me/devices/{laptop}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (_, body) = browser(&server, &ann, Method::GET, "/api/me/devices", None).await;
    assert_eq!(body.as_array().unwrap().len(), 1, "{body}");

    // A change needs the page's own Origin.
    let response = reqwest::Client::new()
        .delete(server.url(&format!("/api/me/devices/{desktop}")))
        .header("Cookie", ann.cookie.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn admin_removes_anyones_device_others_cannot() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (key, id) = key_for(&server, &ann, "Ann's laptop").await;
    let their = format!("/api/users/{}/devices", ann.id.0);

    // A plain person sees and removes nothing of anyone else's, whatever the answer says.
    let (status, body) = browser(&server, &bob, Method::GET, &their, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = browser(
        &server,
        &bob,
        Method::DELETE,
        &format!("{their}/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Not even their own, by this route.
    let (status, _) = browser(
        &server,
        &ann,
        Method::GET,
        &format!("/api/users/{}/devices", ann.id.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = browser(&server, &root, Method::GET, &their, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body[0]["id"], id.to_string());

    // A key that is not that person's is not found, even for an administrator.
    let (status, body) = browser(
        &server,
        &root,
        Method::DELETE,
        &format!("/api/users/{}/devices/{id}", bob.id.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = browser(
        &server,
        &root,
        Method::DELETE,
        &format!("{their}/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&key), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // The record says who did it, and to whom.
    let events = server
        .records_db()
        .events_of_kind("device.removed")
        .await
        .unwrap();
    assert!(
        events.iter().any(|e| e.actor == Some(root.id)
            && e.subject == Some(ann.id)
            && e.detail["device"] == "Ann's laptop"),
        "{events:?}"
    );
}

#[tokio::test]
async fn sign_out_everywhere_and_a_password_reset_remove_device_keys() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;

    // Signing a person out everywhere ends their PCs' keys too, each recorded as removed.
    let (laptop, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (desktop, _) = key_for(&server, &ann, "Ann's desktop").await;
    let (bobs, _) = key_for(&server, &bob, "Bob's PC").await;
    let (status, body) = browser(
        &server,
        &root,
        Method::POST,
        &format!("/api/admin/users/{}/sign-out", ann.id.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for key in [&laptop, &desktop] {
        let (status, _) = sync(&server, Method::GET, "/api/sync/v1/me", Some(key), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    // Someone else's key is untouched.
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&bobs), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events = server
        .records_db()
        .events_of_kind("device.removed")
        .await
        .unwrap();
    for device in ["Ann's laptop", "Ann's desktop"] {
        assert!(
            events.iter().any(|e| e.actor == Some(root.id)
                && e.subject == Some(ann.id)
                && e.detail["device"] == device),
            "{device}: {events:?}"
        );
    }

    // So does a password reset.
    let (status, body) = browser(
        &server,
        &root,
        Method::POST,
        &format!("/api/admin/users/{}/password", bob.id.0),
        Some(json!({ "password": "a brand new password" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = sync(&server, Method::GET, "/api/sync/v1/me", Some(&bobs), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let events = server
        .records_db()
        .events_of_kind("device.removed")
        .await
        .unwrap();
    assert!(
        events.iter().any(|e| e.actor == Some(root.id)
            && e.subject == Some(bob.id)
            && e.detail["device"] == "Bob's PC"),
        "{events:?}"
    );
}

async fn create_site(server: &Site, admin: &TestUser, name: &str) -> String {
    let (status, body) = browser(
        server,
        admin,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_owned()
}

/// A new library named `name` in the site `site`, as `admin`.
async fn create_library(server: &Site, admin: &TestUser, site: &str, name: &str) -> NodeId {
    let (status, body) = browser(
        server,
        admin,
        Method::POST,
        &format!("/api/sites/{site}/libraries"),
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    NodeId(body["id"].as_str().unwrap().parse().unwrap())
}

#[tokio::test]
async fn libraries_lists_only_what_the_caller_opens() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let ann = server.user("ann").await;
    let db = server.records_db();

    let alpha = create_site(&server, &root, "Alpha docs").await;
    let beta = create_site(&server, &root, "Beta docs").await;
    let (status, ann_gets) = browser(
        &server,
        &root,
        Method::PUT,
        &format!("/api/nodes/{alpha}/access"),
        Some(json!({ "email": ann.email, "role": "viewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{ann_gets}");

    // Two GitHub libraries in Alpha, one read-only and one as configured read and write; one
    // more ordinary library in Beta, which Ann cannot open.
    let ro = create_library(&server, &root, &alpha, "Repo RO").await;
    let rw = create_library(&server, &root, &alpha, "Repo RW").await;
    for library in [ro, rw] {
        let mode = SourceMode::ReadOnly;
        db.connect_source(&NewSource {
            library,
            kind: SourceKind::Github,
            owner: "octo".to_owned(),
            repo: "handbook".to_owned(),
            branch: "main".to_owned(),
            folder: String::new(),
            location: None,
            mode,
            token: None,
            poll_seconds: 300,
            connected_by: root.id,
        })
        .await
        .unwrap();
    }
    // Connecting read and write needs a token and a check; the mode is set as it would be.
    sqlx::query("update library_sources set mode = 'read_write' where library_id = $1")
        .bind(rw.0)
        .execute(db.test_pool())
        .await
        .unwrap();
    let secret = create_library(&server, &root, &beta, "Secret plans").await;

    // A list in Alpha is not a library, and is never listed (D267).
    let column = Uuid::new_v4();
    let content_type = Uuid::new_v4();
    let (status, body) = browser(
        &server,
        &root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": column, "name": "Title", "description": "", "group": "General",
            "kind": { "kind": "text", "multiline": false, "max_length": 255 },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = browser(
        &server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type, "name": "Thing", "description": "", "parent": null,
            "fields": [{
                "column": column, "required": false, "hidden": false, "default": null,
                "read_only": false, "indexed": false, "unique": false,
            }],
            "groups": [], "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = browser(
        &server,
        &root,
        Method::POST,
        &format!("/api/sites/{alpha}/lists"),
        Some(json!({ "name": "Tasks list", "type": content_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (status, body) = sync(
        &server,
        Method::GET,
        "/api/sync/v1/libraries",
        Some(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["next"], Value::Null);
    let listed = body["libraries"].as_array().unwrap();
    let names: Vec<&str> = listed.iter().map(|l| l["name"].as_str().unwrap()).collect();
    // The site's own library comes first by name ("Documents" sorts before "Repo ...").
    assert_eq!(names.len(), 3, "{body}");
    assert_eq!(&names[1..], ["Repo RO", "Repo RW"], "{body}");
    assert!(
        listed
            .iter()
            .all(|l| l["site"]["name"] == "Alpha docs" && l["site"]["id"] == alpha.as_str()),
        "{body}"
    );
    assert!(!body.to_string().contains("Secret plans"), "{body}");
    assert!(!body.to_string().contains("Tasks list"), "{body}");
    assert!(!body.to_string().contains(&secret.0.to_string()), "{body}");
    assert!(!body.to_string().contains("Beta docs"), "{body}");

    let first = &listed[0];
    assert_eq!(first["kind"], "sharecraft");
    assert_eq!(first["read_only"], false);
    assert_eq!(first["on_demand"], false);
    assert_eq!(first["files"], 0);
    assert_eq!(first["size"], 0);
    // The role id, as the roles of `/permissions` name it, not its display name.
    assert_eq!(first["role"], "viewer");
    let (read_only, read_write) = (&listed[1], &listed[2]);
    assert_eq!(read_only["id"], ro.0.to_string());
    assert_eq!(read_only["kind"], "github");
    assert_eq!(read_only["read_only"], true);
    assert_eq!(read_write["id"], rw.0.to_string());
    assert_eq!(read_write["kind"], "github");
    assert_eq!(read_write["read_only"], false);
    for each in [read_only, read_write] {
        assert!(
            each["size"].is_number() && each["files"].is_number(),
            "{each}"
        );
    }

    // The administrator opens everything, in order of site name.
    let (admin_key, _) = key_for(&server, &root, "Root's laptop").await;
    let (status, body) = sync(
        &server,
        Method::GET,
        "/api/sync/v1/libraries",
        Some(&admin_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sites: Vec<&str> = body["libraries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["site"]["name"].as_str().unwrap())
        .collect();
    assert!(sites.contains(&"Beta docs"), "{body}");
    assert!(sites.windows(2).all(|w| w[0] <= w[1]), "{sites:?}");
}
