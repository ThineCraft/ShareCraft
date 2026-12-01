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
        json!({ "total": 3, "admins": 1, "disabled": 1, "never_signed_in": 1 }),
        "dee ({dee}) has never signed in; bob is disabled"
    );
    assert_eq!(body["requests_open"], 0);
    assert_eq!(body["quarantine"], 0);
    assert_eq!(body["scanner"], false);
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
