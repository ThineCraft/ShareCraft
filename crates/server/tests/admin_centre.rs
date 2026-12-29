//! The Admin centre's own routes: the overview's figures, for administrators only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{TestServer, TestUser, spawn_server};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

/// Sends one request as `user` and returns the status and JSON body (`null` when empty).
async fn call(
    server: &TestServer,
    user: Option<&TestUser>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = server.http(user).request(method, server.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let bytes = response.bytes().await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, body)
}

#[tokio::test]
async fn the_overview_counts_people_sites_and_sign_ins() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let bob = server.user("bob").await;

    // An account that never signs in, and one that is disabled.
    let (status, made) = call(
        &server,
        Some(&root),
        Method::POST,
        "/api/admin/users",
        Some(json!({ "email": "dee@test.invalid", "name": "Dee", "password": "a long enough password" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let dee = made["id"].as_str().unwrap().to_owned();
    let (status, _) = call(
        &server,
        Some(&root),
        Method::POST,
        &format!("/api/admin/users/{}/disable", bob.id.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // A refused sign-in for a known account.
    let refused = server
        .http(None)
        .post(server.url("/api/session"))
        .json(&json!({ "email": "dee@test.invalid", "password": "not the password" }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

    let (status, body) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/overview",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["people"],
        json!({ "total": 3, "admins": 1, "disabled": 1, "never_signed_in": 1, "stale_admins": 0 }),
        "dee ({dee}) has never signed in; bob is disabled"
    );
    assert_eq!(body["requests_open"], 0);
    assert_eq!(body["blocked_types"], 0);
    // An administrator who has never signed in counts as stale.
    let (status, _) = call(
        &server,
        Some(&root),
        Method::POST,
        "/api/admin/users",
        Some(json!({ "email": "eve@test.invalid", "name": "Eve", "password": "a long enough password", "is_admin": true })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, again) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/overview",
        None,
    )
    .await;
    assert_eq!(again["people"]["stale_admins"], 1);
    assert_eq!(body["quarantine"], 0);
    assert_eq!(body["scanner"], false);
    assert_eq!(
        body["sources"],
        json!({ "total": 0, "failing": 0, "waiting": 0 })
    );
    assert_eq!(body["sharing"]["anyone_links"], false);
    assert!(body["sites"]["active"].as_u64().is_some());
    assert!(body["sites"]["top"].as_array().unwrap().len() <= 5);

    let days = body["sign_ins"].as_array().unwrap();
    assert_eq!(days.len(), 14);
    let today = days.last().unwrap();
    assert_eq!(
        today["day"],
        time::OffsetDateTime::now_utc().date().to_string()
    );
    assert!(today["sign_ins"].as_i64().unwrap() >= 2, "{today}");
    assert_eq!(today["failed"], 1);
    let total: i64 = days.iter().map(|d| d["sign_ins"].as_i64().unwrap()).sum();
    assert_eq!(total, today["sign_ins"].as_i64().unwrap());
}

#[tokio::test]
async fn overview_reports_https_off() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let (status, body) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/overview",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["https"],
        json!({ "mode": "off", "expires": null, "last_error": null })
    );
}

#[tokio::test]
async fn only_administrators_see_the_overview() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (status, _) = call(
        &server,
        Some(&ann),
        Method::GET,
        "/api/admin/overview",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&server, None, Method::GET, "/api/admin/overview", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_activity_log_pages_and_filters_the_event_log() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let bob = server.user("bob").await;
    for _ in 0..3 {
        let (status, _) = call(
            &server,
            Some(&root),
            Method::POST,
            &format!("/api/admin/users/{}/disable", bob.id.0),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(
            &server,
            Some(&root),
            Method::POST,
            &format!("/api/admin/users/{}/enable", bob.id.0),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    // Only the people events, two at a time, newest first, with names.
    let (status, page) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/events?kinds=user.&limit=2",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let events = page["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "user.enabled");
    assert_eq!(events[1]["kind"], "user.disabled");
    assert_eq!(events[0]["actor"]["id"], root.id.0.to_string());
    assert_eq!(events[0]["subject"]["id"], bob.id.0.to_string());
    assert!(events[0]["actor"]["name"].is_string());
    assert!(events[0]["at"].as_str().unwrap().ends_with('Z'));
    assert!(events[0]["id"].as_i64().unwrap() > events[1]["id"].as_i64().unwrap());

    // Following `next` to the end: every user event once, then `next` is null.
    let mut seen = 2;
    let mut next = page["next"].clone();
    while let Some(before) = next.as_i64() {
        let (_, page) = call(
            &server,
            Some(&root),
            Method::GET,
            &format!("/api/admin/events?kinds=user.&limit=2&before={before}"),
            None,
        )
        .await;
        seen += page["events"].as_array().unwrap().len();
        next = page["next"].clone();
    }
    // root's and bob's creation, three disables and three enables.
    assert_eq!(seen, 8);

    // A person's own events: what they did and what was done to them.
    let (_, mine) = call(
        &server,
        Some(&root),
        Method::GET,
        &format!("/api/admin/events?person={}&kinds=session.", bob.id.0),
        None,
    )
    .await;
    let kinds: Vec<&str> = mine["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"session.started"), "{kinds:?}");
    assert!(
        mine["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["subject"]["id"] == bob.id.0.to_string())
    );

    // A wildcard in a prefix is refused, not matched.
    for bad in [
        "kinds=user%25",
        "kinds=USER.",
        "limit=0",
        "limit=201",
        "days=0",
        "before=0",
        "person=nope",
    ] {
        let (status, _) = call(
            &server,
            Some(&root),
            Method::GET,
            &format!("/api/admin/events?{bad}"),
            None,
        )
        .await;
        assert!(
            status == StatusCode::UNPROCESSABLE_ENTITY || status == StatusCode::BAD_REQUEST,
            "{bad}: {status}"
        );
    }
    // bob's session ended when he was disabled; another person is refused.
    let cy = server.user("cy").await;
    let (status, _) = call(&server, Some(&cy), Method::GET, "/api/admin/events", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn administrators_are_made_and_unmade_but_one_always_stays() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let bob = server.user("bob").await;
    let set = |user: &TestUser, who: &TestUser, is_admin: bool| {
        let path = format!("/api/admin/users/{}/admin", who.id.0);
        let user = user.clone();
        let server = &server;
        async move {
            call(
                server,
                Some(&user),
                Method::POST,
                &path,
                Some(json!({ "is_admin": is_admin })),
            )
            .await
        }
    };

    // bob cannot make himself one.
    assert_eq!(set(&bob, &bob, true).await.0, StatusCode::FORBIDDEN);
    // root makes bob one; doing it again changes nothing.
    assert_eq!(set(&root, &bob, true).await.0, StatusCode::NO_CONTENT);
    assert_eq!(set(&root, &bob, true).await.0, StatusCode::NO_CONTENT);
    let (_, users) = call(&server, Some(&root), Method::GET, "/api/admin/users", None).await;
    let bob_row = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == bob.id.0.to_string())
        .unwrap();
    assert_eq!(bob_row["is_admin"], true);
    // bob, now an administrator, takes it from root; then bob, the last, cannot lose it.
    assert_eq!(set(&bob, &root, false).await.0, StatusCode::NO_CONTENT);
    let (status, body) = set(&bob, &bob, false).await;
    assert_eq!(
        (status, body),
        (StatusCode::CONFLICT, json!({ "error": "last_admin" }))
    );
    // root is no longer one.
    assert_eq!(set(&root, &bob, false).await.0, StatusCode::FORBIDDEN);

    // Each change is in the log, once.
    let (_, page) = call(
        &server,
        Some(&bob),
        Method::GET,
        "/api/admin/events?kinds=user.admin_",
        None,
    )
    .await;
    let kinds: Vec<&str> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["user.admin_revoked", "user.admin_granted"]);
}

#[tokio::test]
async fn an_administrator_sets_a_new_password_and_signs_people_out() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let bob = server.user("bob").await;
    let cy = server.user("cy").await;

    // Open sessions are counted per person.
    let (_, users) = call(&server, Some(&root), Method::GET, "/api/admin/users", None).await;
    let row = |users: &Value, who: &TestUser| {
        users
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["id"] == who.id.0.to_string())
            .unwrap()
            .clone()
    };
    assert_eq!(row(&users, &bob)["sessions"], 1);

    // Too short a password is refused, and bob is still signed in.
    let path = format!("/api/admin/users/{}/password", bob.id.0);
    let (status, body) = call(
        &server,
        Some(&root),
        Method::POST,
        &path,
        Some(json!({ "password": "short" })),
    )
    .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "error": "weak_password" })
        )
    );
    assert_eq!(
        call(&server, Some(&bob), Method::GET, "/api/me", None)
            .await
            .0,
        StatusCode::OK
    );

    // A new password signs bob out everywhere; the new one works.
    let (status, body) = call(
        &server,
        Some(&root),
        Method::POST,
        &path,
        Some(json!({ "password": "a brand new password" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sessions_ended"], 1);
    assert_eq!(
        call(&server, Some(&bob), Method::GET, "/api/me", None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let signed_in = server
        .http(None)
        .post(server.url("/api/session"))
        .json(&json!({ "email": bob.email, "password": "a brand new password" }))
        .send()
        .await
        .unwrap();
    assert_eq!(signed_in.status(), StatusCode::NO_CONTENT);

    // Signing cy out everywhere ends cy's session; cy cannot do it to others.
    let (status, _) = call(
        &server,
        Some(&cy),
        Method::POST,
        &format!("/api/admin/users/{}/sign-out", bob.id.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = call(
        &server,
        Some(&root),
        Method::POST,
        &format!("/api/admin/users/{}/sign-out", cy.id.0),
        None,
    )
    .await;
    assert_eq!(
        (status, body["sessions_ended"].clone()),
        (StatusCode::OK, json!(1))
    );
    assert_eq!(
        call(&server, Some(&cy), Method::GET, "/api/me", None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (_, users) = call(&server, Some(&root), Method::GET, "/api/admin/users", None).await;
    assert_eq!(row(&users, &cy)["sessions"], 0);

    // An unknown account is 404; both changes are in the log without the password.
    let (status, _) = call(
        &server,
        Some(&root),
        Method::POST,
        &format!("/api/admin/users/{}/sign-out", uuid::Uuid::new_v4()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, page) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/events?kinds=user.password_set,user.signed_out",
        None,
    )
    .await;
    let text = page.to_string();
    assert!(
        text.contains("user.password_set") && text.contains("user.signed_out"),
        "{text}"
    );
    assert!(!text.contains("a brand new password"));
}

#[tokio::test]
async fn live_mode_asks_only_for_what_came_since() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let (_, page) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/events?limit=1",
        None,
    )
    .await;
    let newest = page["events"][0]["id"].as_i64().unwrap();
    let since = format!("/api/admin/events?after={newest}");
    let (status, nothing) = call(&server, Some(&root), Method::GET, &since, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(nothing["events"], json!([]));
    let bob = server.user("bob").await;
    let (_, news) = call(&server, Some(&root), Method::GET, &since, None).await;
    let events = news["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(events.iter().all(|e| e["id"].as_i64().unwrap() > newest));
    assert!(
        events
            .iter()
            .any(|e| e["subject"]["id"] == bob.id.0.to_string())
    );
    let (status, _) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/events?after=-1",
        None,
    )
    .await;
    assert!(status.is_client_error());
}

#[tokio::test]
async fn the_heatmap_counts_sign_ins_by_weekday_and_hour() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let bob = server.user("bob").await;
    let refused = server
        .http(None)
        .post(server.url("/api/session"))
        .json(&json!({ "email": bob.email, "password": "not the password" }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

    let (status, _) = call(
        &server,
        Some(&bob),
        Method::GET,
        "/api/admin/sign-in-hours",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/sign-in-hours",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["time_zone"], "UTC");
    assert_eq!(body["days"], 30);
    let hours = body["hours"].as_array().unwrap();
    let total = |key: &str| hours.iter().map(|h| h[key].as_i64().unwrap()).sum::<i64>();
    assert!(total("sign_ins") >= 2, "{body}");
    assert_eq!(total("failed"), 1, "{body}");
    let now = time::OffsetDateTime::now_utc();
    let refused_at = hours
        .iter()
        .find(|h| h["failed"].as_i64() == Some(1))
        .unwrap();
    assert_eq!(
        refused_at["dow"].as_i64(),
        Some(i64::from(now.weekday().number_from_monday()))
    );
    assert!(refused_at["hour"].as_i64().unwrap() <= 23);
}
