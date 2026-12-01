//! The Admin centre's view of connected storage: every connected library across sites.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::NodeId;
use common::{TestServer, TestUser, spawn_server};
use records::{NewSource, SourceKind, SourceMode};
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

/// A new site named `name` and its first library, as `root`.
async fn site_and_library(server: &TestServer, root: &TestUser, name: &str) -> (String, NodeId) {
    let (status, site) = call(
        server,
        Some(root),
        Method::POST,
        "/api/sites",
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    let site = site["id"].as_str().unwrap().to_owned();
    let (status, page) = call(
        server,
        Some(root),
        Method::GET,
        &format!("/api/nodes/{site}/children"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let library = page["items"][0]["id"].as_str().unwrap().parse().unwrap();
    (site, NodeId(library))
}

#[tokio::test]
async fn administrators_see_every_connected_library() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let bob = server.user("bob").await;

    let (status, body) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/sources",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["libraries"], json!([]));

    let (site, library) = site_and_library(&server, &root, "Docs site").await;
    server
        .db
        .db
        .connect_source(&NewSource {
            library,
            kind: SourceKind::Github,
            owner: "octo".to_owned(),
            repo: "handbook".to_owned(),
            branch: "main".to_owned(),
            folder: "guides".to_owned(),
            location: None,
            mode: SourceMode::ReadOnly,
            token: None,
            poll_seconds: 300,
            connected_by: root.id,
        })
        .await
        .unwrap();

    let (status, body) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/sources",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let libraries = body["libraries"].as_array().unwrap();
    assert_eq!(libraries.len(), 1, "{body}");
    let found = &libraries[0];
    assert_eq!(found["library"]["id"], library.0.to_string());
    assert_eq!(found["site"]["id"], site);
    assert_eq!(found["site"]["name"], "Docs site");
    assert_eq!(found["site"]["archived"], false);
    assert_eq!(found["kind"], "github");
    assert_eq!(found["mode"], "read_only");
    assert_eq!(found["state"], "connecting");
    assert_eq!(found["place"], "octo/handbook/guides");
    assert_eq!(found["poll_seconds"], 300);
    assert_eq!(found["writes_pending"], 0);
    assert_eq!(found["writes_failed"], 0);
    assert_eq!(found["write_state"], "ok");

    // The overview counts it, and nothing is failing yet.
    let (status, overview) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/overview",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_eq!(
        overview["sources"],
        json!({ "total": 1, "failing": 0, "waiting": 0 })
    );

    // Not for anyone else.
    let (status, _) = call(&server, Some(&bob), Method::GET, "/api/admin/sources", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_event_log_narrows_to_one_library() {
    let server = spawn_server().await;
    let root = server.admin("root").await;
    let (_, library) = site_and_library(&server, &root, "Docs site").await;
    let (_, other) = site_and_library(&server, &root, "Other site").await;
    server
        .db
        .db
        .connect_source(&NewSource {
            library,
            kind: SourceKind::Github,
            owner: "octo".to_owned(),
            repo: "handbook".to_owned(),
            branch: "main".to_owned(),
            folder: String::new(),
            location: None,
            mode: SourceMode::ReadOnly,
            token: None,
            poll_seconds: 300,
            connected_by: root.id,
        })
        .await
        .unwrap();
    let (status, body) = call(
        &server,
        Some(&root),
        Method::PATCH,
        &format!("/api/libraries/{}/source", library.0),
        Some(json!({ "poll_seconds": 600 })),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");

    // The change is written to the log in the background.
    let path = format!("/api/admin/events?node={}&kinds=source.", library.0);
    let mut kinds = Vec::new();
    for _ in 0..50 {
        let (status, page) = call(&server, Some(&root), Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        kinds = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_owned())
            .collect();
        if !kinds.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(kinds, ["source.changed"]);
    let (_, page) = call(
        &server,
        Some(&root),
        Method::GET,
        &format!("/api/admin/events?node={}&kinds=source.", other.0),
        None,
    )
    .await;
    assert_eq!(page["events"], json!([]));
    let (status, _) = call(
        &server,
        Some(&root),
        Method::GET,
        "/api/admin/events?node=nope",
        None,
    )
    .await;
    assert!(status.is_client_error(), "{status}");
}
