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
use common::{Site, TestUser, spawn_server};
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
        "/api/uploads/00000000-0000-0000-0000-000000000000",
    ] {
        let (status, body) = sync(&server, Method::GET, path, Some(&key), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} {body}");
        assert_eq!(body["error"], "not_signed_in", "{path}");
    }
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
    let pool = server.records_db().test_pool().clone();

    // Unset means on.
    let (status, body) = sync(&server, Method::GET, "/api/sync/v1/server", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "ShareCraft");
    assert_eq!(body["versions"], json!(["v1"]));
    assert_eq!(body["sync"], true);
    assert_eq!(body["connect"], "/connect-device");

    let set = |value: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "insert into settings (key, value) values ('desktop_sync', $1::jsonb) \
                 on conflict (key) do update set value = excluded.value",
            )
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    set("false").await;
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

    set("true").await;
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
    assert_eq!(first["role"], "Viewer");
    let (read_only, read_write) = (&listed[1], &listed[2]);
    assert_eq!(read_only["id"], ro.0.to_string());
    assert_eq!(read_only["kind"], "github");
    assert_eq!(read_only["read_only"], true);
    assert_eq!(read_write["id"], rw.0.to_string());
    assert_eq!(read_write["kind"], "github");
    assert_eq!(read_write["read_only"], false);
    for each in [read_only, read_write] {
        assert!(each["size"].is_number() && each["files"].is_number(), "{each}");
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
