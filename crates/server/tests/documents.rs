//! Documents, sharing and people over HTTP.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::NodeId;
use common::{TestServer, TestUser, spawn_server};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

fn error(code: &str) -> Value {
    json!({ "error": code })
}

/// Sends one request as `user` (or unsigned) and returns the status and JSON body (`null` when
/// the body is empty).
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

/// `POST /api/docs` with `body`, as `user`, into their own folder unless `body` names a
/// parent.
async fn post_doc(server: &TestServer, user: &TestUser, mut body: Value) -> (StatusCode, Value) {
    if body.get("parent").is_none() {
        body["parent"] = json!(server.home_of(user).await.0.to_string());
    }
    call(server, Some(user), Method::POST, "/api/docs", Some(body)).await
}

/// The children of `folder` that `user` can see; none when they can reach nothing there.
async fn listed_in(server: &TestServer, user: &TestUser, folder: NodeId) -> Value {
    let (status, body) = call(
        server,
        Some(user),
        Method::GET,
        &format!("/api/nodes/{}/children", folder.0),
        None,
    )
    .await;
    if status == StatusCode::NOT_FOUND {
        return json!([]);
    }
    assert_eq!(status, StatusCode::OK);
    body["items"].clone()
}

/// The assignments on the scope that decides access to `doc`, as its owner `user` sees them.
async fn grants(server: &TestServer, user: &TestUser, doc: &str) -> Value {
    let (status, body) = call(
        server,
        Some(user),
        Method::GET,
        &format!("/api/docs/{doc}/access"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body["assignments"].clone()
}

/// Creates a document in `user`'s own folder (so they own it) and returns its id.
async fn create_doc(server: &TestServer, user: &TestUser, name: &str) -> String {
    let (status, body) = post_doc(server, user, json!({ "name": name })).await;
    assert_eq!(status, StatusCode::CREATED);
    body["id"].as_str().unwrap().to_owned()
}

/// Shares `doc` with `email` as `role`, as `owner`.
async fn share(server: &TestServer, owner: &TestUser, doc: &str, email: &str, role: &str) {
    let (status, _) = call(
        server,
        Some(owner),
        Method::PUT,
        &format!("/api/docs/{doc}/access"),
        Some(json!({ "email": email, "role": role })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn creator_owns_and_lists_the_new_document() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;

    let (status, body) = post_doc(&server, &ann, json!({ "name": "  Plans " })).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["name"], "Plans");
    assert_eq!(body["access"], common::role_access("owner"));
    let id = body["id"].as_str().unwrap().to_owned();

    // The name is optional.
    let (status, body) = post_doc(&server, &ann, json!({})).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["name"], "Untitled");

    let list = listed_in(&server, &ann, server.home_of(&ann).await).await;
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 2);
    let plans = list.iter().find(|d| d["id"] == id.as_str()).unwrap();
    assert_eq!(plans["name"], "Plans");
    assert_eq!(plans["access"], common::role_access("owner"));
    assert_eq!(plans["revised_at"], Value::Null);

    let (status, doc) = call(
        &server,
        Some(&ann),
        Method::GET,
        &format!("/api/docs/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        doc,
        json!({
            "id": id,
            "name": "Plans",
            "editor": "text",
            "access": common::role_access("owner"),
            "revision": null,
            "session": "text",
            "live": { "behind": false, "head": 0, "stored_through": 0 }
        })
    );

    // Names the records layer refuses, and ids that are not ids.
    let (status, body) = post_doc(&server, &ann, json!({ "name": "a/b" })).await;
    assert_eq!(
        (status, body),
        (StatusCode::UNPROCESSABLE_ENTITY, error("invalid_name"))
    );
    let (status, body) = call(
        &server,
        Some(&ann),
        Method::GET,
        "/api/docs/not-an-id",
        None,
    )
    .await;
    assert_eq!(
        (status, body),
        (StatusCode::UNPROCESSABLE_ENTITY, error("invalid_request"))
    );
}

/// Checks the cross-reference table of a small classic PDF: `startxref` points at `xref`, and
/// every entry in use points at its object.
fn assert_pdf_is_whole(bytes: &[u8]) {
    assert!(bytes.starts_with(b"%PDF-1."), "header");
    assert!(bytes.ends_with(b"%%EOF\n"), "end");
    // The offsets are of bytes, so the text must be ASCII but for the comment under the header.
    let text: String = bytes.iter().map(|&b| char::from(b)).collect();
    let at = |offset: &str| -> String {
        let offset: usize = offset.trim().parse().unwrap();
        text.chars().skip(offset).collect()
    };
    let (_, tail) = text.rsplit_once("startxref\n").expect("startxref");
    let table = at(tail.lines().next().unwrap());
    let mut lines = table.lines();
    assert_eq!(lines.next(), Some("xref"));
    let count: usize = lines
        .next()
        .unwrap()
        .strip_prefix("0 ")
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(lines.next(), Some("0000000000 65535 f "));
    for number in 1..count {
        let entry = lines.next().unwrap();
        let offset = entry.strip_suffix(" 00000 n ").expect("entry");
        assert!(
            at(offset).starts_with(&format!("{number} 0 obj")),
            "{number}"
        );
    }
}

#[tokio::test]
async fn a_new_pdf_is_a_valid_blank_a4_page() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;

    let (status, body) = post_doc(
        &server,
        &ann,
        json!({ "name": "Blank.pdf", "editor": "pdfcraft" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["editor"], "pdfcraft");
    assert_eq!(body["access"], common::role_access("owner"));
    let id = body["id"].as_str().unwrap();

    let response = server
        .http(Some(&ann))
        .get(server.url(&format!("/api/docs/{id}/content")))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.bytes().await.unwrap();
    assert_pdf_is_whole(&bytes);
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("/Count 1"), "one page");
    assert!(text.contains("/MediaBox [0 0 595 842]"), "A4");

    // The name ends with the extension, as any file document's does.
    let (status, body) = post_doc(
        &server,
        &ann,
        json!({ "name": "Blank", "editor": "pdfcraft" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "wrong_extension");
}

#[tokio::test]
async fn stranger_gets_404_for_document_and_its_access_list() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let id = create_doc(&server, &ann, "Secret").await;
    let unknown = uuid::Uuid::new_v4();

    let (status, body) = call(
        &server,
        Some(&bob),
        Method::GET,
        &format!("/api/docs/{id}"),
        None,
    )
    .await;
    assert_eq!((status, body), (StatusCode::NOT_FOUND, error("not_found")));
    let (status, body) = call(
        &server,
        Some(&bob),
        Method::GET,
        &format!("/api/docs/{unknown}"),
        None,
    )
    .await;
    assert_eq!((status, body), (StatusCode::NOT_FOUND, error("not_found")));

    let (status, body) = call(
        &server,
        Some(&bob),
        Method::GET,
        &format!("/api/docs/{id}/access"),
        None,
    )
    .await;
    assert_eq!((status, body), (StatusCode::NOT_FOUND, error("not_found")));
    let (status, body) = call(
        &server,
        Some(&bob),
        Method::PUT,
        &format!("/api/docs/{id}/access"),
        Some(json!({ "email": ann.email, "role": "viewer" })),
    )
    .await;
    assert_eq!((status, body), (StatusCode::NOT_FOUND, error("not_found")));

    let (_, sites) = call(&server, Some(&bob), Method::GET, "/api/sites", None).await;
    assert_eq!(sites, json!([]));
    let list = listed_in(&server, &bob, server.home_of(&ann).await).await;
    assert_eq!(list, json!([]));
}

#[tokio::test]
async fn owner_shares_by_email_and_the_grantee_lists_the_document() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let id = create_doc(&server, &ann, "Shared").await;

    share(&server, &ann, &id, &bob.email, "viewer").await;
    let home = server.home_of(&ann).await;
    let list = listed_in(&server, &bob, home).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], id.as_str());
    assert_eq!(list[0]["access"], common::role_access("viewer"));
    let (status, doc) = call(
        &server,
        Some(&bob),
        Method::GET,
        &format!("/api/docs/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(doc["access"], common::role_access("viewer"));

    // Changing the role replaces it.
    share(&server, &ann, &id, &bob.email, "editor").await;
    let access = grants(&server, &ann, &id).await;
    let access = access.as_array().unwrap();
    assert_eq!(access.len(), 2);
    let row = access
        .iter()
        .find(|r| r["principal"]["email"] == bob.email.as_str())
        .unwrap();
    assert_eq!(row["role"], json!({ "id": "editor", "name": "Editor" }));
    assert_eq!(row["principal"]["kind"], "user");
    assert_eq!(row["principal"]["id"], bob.id.0.to_string());
    assert!(row["principal"]["name"].is_string());

    // Removing it takes the document away again.
    let (status, _) = call(
        &server,
        Some(&ann),
        Method::DELETE,
        &format!("/api/docs/{id}/access/user/{}", bob.id.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let list = listed_in(&server, &bob, home).await;
    assert_eq!(list, json!([]));

    // An unknown role is not a request we understand.
    let (status, body) = call(
        &server,
        Some(&ann),
        Method::PUT,
        &format!("/api/docs/{id}/access"),
        Some(json!({ "email": bob.email, "role": "boss" })),
    )
    .await;
    assert_eq!(
        (status, body),
        (StatusCode::UNPROCESSABLE_ENTITY, error("invalid_request"))
    );
}

#[tokio::test]
async fn editor_gets_403_managing_access() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let cy = server.user("cy").await;
    let id = create_doc(&server, &ann, "Shared").await;
    share(&server, &ann, &id, &bob.email, "editor").await;

    let forbidden = (StatusCode::FORBIDDEN, error("forbidden"));
    let path = format!("/api/docs/{id}/access");
    let (status, body) = call(&server, Some(&bob), Method::GET, &path, None).await;
    assert_eq!((status, body), forbidden);
    let (status, body) = call(
        &server,
        Some(&bob),
        Method::PUT,
        &path,
        Some(json!({ "email": cy.email, "role": "viewer" })),
    )
    .await;
    assert_eq!((status, body), forbidden);
    // Not even to learn whether an email has an account.
    let (status, body) = call(
        &server,
        Some(&bob),
        Method::PUT,
        &path,
        Some(json!({ "email": "nobody@test.invalid", "role": "viewer" })),
    )
    .await;
    assert_eq!((status, body), forbidden);
    let (status, body) = call(
        &server,
        Some(&bob),
        Method::DELETE,
        &format!("{path}/user/{}", ann.id.0),
        None,
    )
    .await;
    assert_eq!((status, body), forbidden);
}

#[tokio::test]
async fn unknown_email_is_no_such_user() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let id = create_doc(&server, &ann, "Shared").await;
    let (status, body) = call(
        &server,
        Some(&ann),
        Method::PUT,
        &format!("/api/docs/{id}/access"),
        Some(json!({ "email": "nobody@test.invalid", "role": "viewer" })),
    )
    .await;
    assert_eq!(
        (status, body),
        (StatusCode::NOT_FOUND, error("no_such_user"))
    );
}

#[tokio::test]
async fn last_owner_cannot_be_removed() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let id = create_doc(&server, &ann, "Mine").await;

    let remove_ann = format!("/api/docs/{id}/access/user/{}", ann.id.0);
    let (status, body) = call(&server, Some(&ann), Method::DELETE, &remove_ann, None).await;
    assert_eq!(
        (status, body),
        (StatusCode::CONFLICT, error("last_manager"))
    );
    // Nor can she demote herself.
    let (status, body) = call(
        &server,
        Some(&ann),
        Method::PUT,
        &format!("/api/docs/{id}/access"),
        Some(json!({ "email": ann.email, "role": "editor" })),
    )
    .await;
    assert_eq!(
        (status, body),
        (StatusCode::CONFLICT, error("last_manager"))
    );

    // With a second owner she can leave.
    share(&server, &ann, &id, &bob.email, "owner").await;
    let (status, _) = call(&server, Some(&ann), Method::DELETE, &remove_ann, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn admin_can_open_and_share_any_document() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let root = server.admin("root").await;
    let id = create_doc(&server, &ann, "Private").await;

    let (status, doc) = call(
        &server,
        Some(&root),
        Method::GET,
        &format!("/api/docs/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(doc["access"], common::role_access("owner"));
    share(&server, &root, &id, &bob.email, "viewer").await;
    let list = listed_in(&server, &bob, server.home_of(&ann).await).await;
    assert_eq!(list[0]["id"], id.as_str());
}

#[tokio::test]
async fn admin_adds_and_disables_a_person() {
    let server = spawn_server().await;
    let root = server.admin("root").await;

    let new = json!({
        "email": "dee@test.invalid",
        "name": "Dee",
        "password": "a long enough password",
        "is_admin": false,
    });
    let (status, body) = call(
        &server,
        Some(&root),
        Method::POST,
        "/api/admin/users",
        Some(new.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let dee = body["id"].as_str().unwrap().to_owned();

    let (status, body) = call(
        &server,
        Some(&root),
        Method::POST,
        "/api/admin/users",
        Some(new),
    )
    .await;
    assert_eq!((status, body), (StatusCode::CONFLICT, error("email_taken")));
    for (field, bad, code) in [
        ("email", "nope", "invalid_email"),
        ("name", "  ", "invalid_name"),
        ("password", "short", "weak_password"),
    ] {
        let mut person = json!({
            "email": "eve@test.invalid",
            "name": "Eve",
            "password": "a long enough password",
            "is_admin": false,
        });
        person[field] = json!(bad);
        let (status, body) = call(
            &server,
            Some(&root),
            Method::POST,
            "/api/admin/users",
            Some(person),
        )
        .await;
        assert_eq!(
            (status, body),
            (StatusCode::UNPROCESSABLE_ENTITY, error(code)),
            "{field}"
        );
    }

    let (status, users) = call(&server, Some(&root), Method::GET, "/api/admin/users", None).await;
    assert_eq!(status, StatusCode::OK);
    let row = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == dee.as_str())
        .unwrap();
    let mut row = row.clone();
    assert!(row["created_at"].as_str().unwrap().ends_with('Z'), "{row}");
    row.as_object_mut().unwrap().remove("created_at");
    assert_eq!(
        row,
        json!({ "id": dee, "email": "dee@test.invalid", "name": "Dee", "is_admin": false, "disabled": false, "last_sign_in": null, "sessions": 0, "microsoft": null, "has_password": true })
    );

    // Dee signs in, is disabled, and her session stops working.
    let response = server
        .http(None)
        .post(server.url("/api/session"))
        .json(&json!({ "email": "dee@test.invalid", "password": "a long enough password" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let dee_user = TestUser {
        id: collab_core::ids::UserId(dee.parse().unwrap()),
        email: "dee@test.invalid".to_owned(),
        cookie: common::session_cookie(response.headers()).unwrap(),
    };
    let (status, _) = call(&server, Some(&dee_user), Method::GET, "/api/me", None).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &server,
        Some(&root),
        Method::POST,
        &format!("/api/admin/users/{dee}/disable"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(&server, Some(&dee_user), Method::GET, "/api/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (_, users) = call(&server, Some(&root), Method::GET, "/api/admin/users", None).await;
    let row = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == dee.as_str())
        .unwrap();
    assert_eq!(row["disabled"], true);
    // Her sign-in is remembered.
    assert!(
        row["last_sign_in"].as_str().unwrap().ends_with('Z'),
        "{row}"
    );

    let (status, _) = call(
        &server,
        Some(&root),
        Method::POST,
        &format!("/api/admin/users/{dee}/enable"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // The only administrator cannot be disabled.
    let (status, body) = call(
        &server,
        Some(&root),
        Method::POST,
        &format!("/api/admin/users/{}/disable", root.id.0),
        None,
    )
    .await;
    assert_eq!((status, body), (StatusCode::CONFLICT, error("last_admin")));
    let (status, body) = call(
        &server,
        Some(&root),
        Method::POST,
        &format!("/api/admin/users/{}/disable", uuid::Uuid::new_v4()),
        None,
    )
    .await;
    assert_eq!((status, body), (StatusCode::NOT_FOUND, error("not_found")));
}

#[tokio::test]
async fn non_admin_gets_403_from_admin_routes() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let other = uuid::Uuid::new_v4();
    let person = json!({
        "email": "dee@test.invalid",
        "name": "Dee",
        "password": "a long enough password",
        "is_admin": false,
    });
    let routes = [
        (Method::GET, "/api/admin/users".to_owned(), None),
        (Method::POST, "/api/admin/users".to_owned(), Some(person)),
        (
            Method::POST,
            format!("/api/admin/users/{other}/disable"),
            None,
        ),
        (
            Method::POST,
            format!("/api/admin/users/{other}/enable"),
            None,
        ),
        // Not even a malformed id gets past the administrator check.
        (
            Method::POST,
            "/api/admin/users/not-an-id/disable".to_owned(),
            None,
        ),
    ];
    for (method, path, body) in routes {
        let (status, answer) = call(&server, Some(&ann), method.clone(), &path, body).await;
        assert_eq!(
            (status, answer),
            (StatusCode::FORBIDDEN, error("forbidden")),
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn unsigned_caller_gets_401_from_every_route() {
    let server = spawn_server().await;
    let id = uuid::Uuid::new_v4();
    let docs_access = format!("/api/docs/{id}/access");
    let node = format!("/api/nodes/{id}");
    // One row per route; add new routes here.
    let routes: Vec<(Method, String, Option<Value>)> = vec![
        (Method::GET, "/api/me".into(), None),
        (Method::DELETE, "/api/session".into(), None),
        (Method::GET, "/api/sites".into(), None),
        (
            Method::POST,
            "/api/sites".into(),
            Some(json!({ "name": "S" })),
        ),
        (Method::GET, node.clone(), None),
        (Method::PATCH, node.clone(), Some(json!({ "name": "N" }))),
        (Method::DELETE, node.clone(), None),
        (Method::GET, format!("{node}/children"), None),
        (
            Method::POST,
            format!("{node}/children"),
            Some(json!({ "kind": "folder", "name": "F" })),
        ),
        (Method::GET, format!("{node}/access"), None),
        (
            Method::PUT,
            format!("{node}/access"),
            Some(json!({ "email": "a@test.invalid", "role": "viewer" })),
        ),
        (Method::DELETE, format!("{node}/access/user/{id}"), None),
        (
            Method::POST,
            format!("{node}/inheritance"),
            Some(json!({ "inherit": false })),
        ),
        (
            Method::POST,
            "/api/docs".into(),
            Some(json!({ "parent": id.to_string() })),
        ),
        (
            Method::POST,
            format!("/api/docs/upload?parent={id}&name=A.xlsx"),
            None,
        ),
        (Method::GET, format!("/api/docs/{id}"), None),
        (Method::GET, docs_access.clone(), None),
        (Method::GET, format!("/api/docs/{id}/events"), None),
        (
            Method::PUT,
            docs_access,
            Some(json!({ "email": "a@test.invalid", "role": "viewer" })),
        ),
        (
            Method::DELETE,
            format!("/api/docs/{id}/access/user/{id}"),
            None,
        ),
        (Method::GET, "/api/admin/users".into(), None),
        (
            Method::POST,
            "/api/admin/users".into(),
            Some(
                json!({ "email": "a@test.invalid", "name": "A", "password": "a long enough password", "is_admin": false }),
            ),
        ),
        (Method::POST, format!("/api/admin/users/{id}/disable"), None),
        (Method::POST, format!("/api/admin/users/{id}/enable"), None),
    ];
    for (method, path, body) in routes {
        let (status, answer) = call(&server, None, method.clone(), &path, body).await;
        assert_eq!(
            (status, answer),
            (StatusCode::UNAUTHORIZED, error("not_signed_in")),
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn creating_a_spreadsheet_records_its_editor() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (status, body) = post_doc(
        &server,
        &ann,
        json!({ "name": "Budget.xlsx", "editor": "gridcraft" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["editor"], "gridcraft");
    let id = body["id"].as_str().unwrap().to_owned();

    let (_, doc) = call(
        &server,
        Some(&ann),
        Method::GET,
        &format!("/api/docs/{id}"),
        None,
    )
    .await;
    assert_eq!(doc["editor"], "gridcraft");
    let list = listed_in(&server, &ann, server.home_of(&ann).await).await;
    assert_eq!(list[0]["editor"], "gridcraft");
    let (_, events) = call(
        &server,
        Some(&ann),
        Method::GET,
        &format!("/api/docs/{id}/events"),
        None,
    )
    .await;
    let created = events
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "document.created")
        .unwrap();
    assert_eq!(created["detail"]["editor"], "gridcraft");

    // The extension must match, and the message says which one.
    let (status, body) = post_doc(
        &server,
        &ann,
        json!({ "name": "Budget.docx", "editor": "gridcraft" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains(".xlsx"));
}

#[tokio::test]
async fn unknown_editor_is_refused() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (status, body) = post_doc(&server, &ann, json!({ "name": "A", "editor": "excel" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "unknown_editor");
    let list = listed_in(&server, &ann, server.home_of(&ann).await).await;
    assert!(list.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn text_documents_still_default() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (status, body) = post_doc(&server, &ann, json!({ "name": "Notes.txt" })).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["editor"], "text");
    let (status, body) = post_doc(
        &server,
        &ann,
        json!({ "name": "Whatever.xlsx", "editor": "text" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["editor"], "text");
}

#[tokio::test]
async fn document_answer_names_the_live_behind_mark() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (status, body) = post_doc(
        &server,
        &ann,
        json!({ "name": "Book.xlsx", "editor": "gridcraft" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let doc = body["id"].as_str().unwrap().to_owned();
    let (status, body) = call(
        &server,
        Some(&ann),
        Method::GET,
        &format!("/api/docs/{doc}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["live"]["behind"], false);
    assert_eq!(body["live"]["head"], 0);
    assert_eq!(body["live"]["stored_through"], 0);
    assert_eq!(body["session"], "file");
}

/// The behind mark is read-only: opening a document that never went live writes no live log.
#[tokio::test]
async fn text_document_answer_is_unchanged_and_writes_no_live_log() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (status, body) = post_doc(&server, &ann, json!({ "name": "Notes" })).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["editor"], "text");
    let doc = body["id"].as_str().unwrap().to_owned();
    for _ in 0..3 {
        let (status, body) = call(
            &server,
            Some(&ann),
            Method::GET,
            &format!("/api/docs/{doc}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["session"], "text");
        assert_eq!(
            body["live"],
            json!({ "behind": false, "head": 0, "stored_through": 0 })
        );
    }
    let rows: i64 = sqlx::query_scalar("select count(*) from live_logs where document_id = $1")
        .bind(uuid::Uuid::parse_str(&doc).unwrap())
        .fetch_one(server.db.db.test_pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);
}
