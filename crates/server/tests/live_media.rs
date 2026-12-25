//! Pictures of a live room, kept by their SHA-256:
//! `PUT` and `GET /api/docs/{id}/live-media/{sha256}`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::DocId;
use common::{TestServer, TestUser, enable_live_gridcraft, spawn_server_config};
use records::{Editor, Principal, pkce_challenge};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sha2::Digest;
use time::OffsetDateTime;
use uuid::Uuid;

const PNG: &str = "image/png";
const MAX_PICTURE: usize = 32 * 1024 * 1024;

fn hex(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A server whose GridCraft files open in a live room.
async fn live_server() -> TestServer {
    spawn_server_config(enable_live_gridcraft).await
}

fn path(doc: DocId, sha256: &str) -> String {
    format!("/api/docs/{}/live-media/{sha256}", doc.0)
}

async fn document(server: &TestServer, owner: &TestUser) -> DocId {
    let doc = DocId(Uuid::new_v4());
    server.create_file_document(doc, owner).await;
    doc
}

async fn put(
    server: &TestServer,
    user: &TestUser,
    doc: DocId,
    sha256: &str,
    mime: &str,
    bytes: &[u8],
) -> reqwest::Response {
    server
        .http(Some(user))
        .put(server.url(&path(doc, sha256)))
        .header(CONTENT_TYPE, mime)
        .body(bytes.to_vec())
        .send()
        .await
        .unwrap()
}

async fn get(server: &TestServer, user: &TestUser, doc: DocId, sha256: &str) -> reqwest::Response {
    server
        .http(Some(user))
        .get(server.url(&path(doc, sha256)))
        .send()
        .await
        .unwrap()
}

async fn set_role(server: &TestServer, owner: &TestUser, doc: DocId, user: &TestUser, role: &str) {
    server
        .records_db()
        .set_access(owner.id, doc, Principal::User(user.id), Some(role))
        .await
        .unwrap();
}

/// The headers that keep a browser from showing or running a picture's bytes.
fn assert_guarded(answer: &reqwest::Response, mime: &str) {
    let header = |name: &str| answer.headers()[name].to_str().unwrap();
    assert_eq!(header("content-type"), mime);
    assert_eq!(header("x-content-type-options"), "nosniff");
    assert_eq!(
        header("content-security-policy"),
        "sandbox; default-src 'none'"
    );
    assert_eq!(header("content-disposition"), "attachment");
    assert_eq!(
        header("cache-control"),
        "private, max-age=31536000, immutable"
    );
}

#[tokio::test]
async fn editor_puts_and_reader_gets_a_picture() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let eve = server.user("eve").await;
    let doc = document(&server, &ann).await;
    set_role(&server, &ann, doc, &bob, "viewer").await;
    let bytes = b"png bytes";
    let sha = hex(bytes);

    let answer = put(&server, &ann, doc, &sha, PNG, bytes).await;
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);
    let answer = put(&server, &ann, doc, &sha, PNG, bytes).await;
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);

    let answer = get(&server, &bob, doc, &sha).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_guarded(&answer, PNG);
    assert_eq!(answer.bytes().await.unwrap().as_ref(), bytes);

    let answer = get(&server, &eve, doc, &sha).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    let answer = get(&server, &ann, doc, &hex(b"absent")).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn svg_is_served_so_that_it_cannot_run() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let doc = document(&server, &ann).await;
    let bytes = br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#;
    let sha = hex(bytes);
    let answer = put(&server, &ann, doc, &sha, "image/svg+xml", bytes).await;
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);
    let answer = get(&server, &ann, doc, &sha).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_guarded(&answer, "image/svg+xml");
}

#[tokio::test]
async fn only_picture_types_are_kept() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let doc = document(&server, &ann).await;
    for (n, mime) in [
        "image/png",
        "image/jpeg",
        "image/gif",
        "image/bmp",
        "image/tiff",
        "image/webp",
        "image/emf",
        "image/x-emf",
        "image/wmf",
        "image/x-wmf",
        "image/svg+xml",
    ]
    .into_iter()
    .enumerate()
    {
        let bytes = format!("picture {n}");
        let answer = put(
            &server,
            &ann,
            doc,
            &hex(bytes.as_bytes()),
            mime,
            bytes.as_bytes(),
        )
        .await;
        assert_eq!(answer.status(), StatusCode::NO_CONTENT, "{mime}");
    }
    for mime in ["text/html", "application/octet-stream", "image/avif", ""] {
        let answer = put(&server, &ann, doc, &hex(b"no"), mime, b"no").await;
        assert_eq!(answer.status(), StatusCode::BAD_REQUEST, "{mime}");
    }
    let answer = get(&server, &ann, doc, &hex(b"no")).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_document_with_no_live_room_takes_no_pictures() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    for (name, editor) in [("notes.txt", Editor::Text), ("paper.pdf", Editor::PdfCraft)] {
        let doc = DocId(Uuid::new_v4());
        server.create_document(doc, name, editor, &ann).await;
        let answer = put(&server, &ann, doc, &hex(b"no"), PNG, b"no").await;
        assert_eq!(answer.status(), StatusCode::CONFLICT, "{name}");
        let body: Value = answer.json().await.unwrap();
        assert_eq!(body["error"], "not_live", "{name}");
        let answer = get(&server, &ann, doc, &hex(b"no")).await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{name}");
    }
}

#[tokio::test]
async fn wrong_hash_is_refused() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let doc = document(&server, &ann).await;
    let other = hex(b"other");
    let answer = put(&server, &ann, doc, &other, PNG, b"png bytes").await;
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
    let answer = put(&server, &ann, doc, "ab", PNG, b"png bytes").await;
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
    let answer = get(&server, &ann, doc, &other).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn over_32_mib_is_refused() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let doc = document(&server, &ann).await;
    let mut bytes = vec![7u8; MAX_PICTURE];
    let answer = put(&server, &ann, doc, &hex(&bytes), PNG, &bytes).await;
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);
    bytes.push(7);

    // A declared length past the limit is refused before any of the body is read.
    let never = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
    let answer = server
        .http(Some(&ann))
        .put(server.url(&path(doc, &hex(&bytes))))
        .header(CONTENT_TYPE, PNG)
        .header(CONTENT_LENGTH, bytes.len())
        .body(reqwest::Body::wrap_stream(never))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Without one, as soon as more arrives.
    let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
        bytes.chunks(1024 * 1024).map(|c| Ok(c.to_vec())).collect();
    let answer = server
        .http(Some(&ann))
        .put(server.url(&path(doc, &hex(&bytes))))
        .header(CONTENT_TYPE, PNG)
        .body(reqwest::Body::wrap_stream(futures_util::stream::iter(
            chunks,
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let answer = get(&server, &ann, doc, &hex(&bytes)).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn full_document_is_refused() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let doc = document(&server, &ann).await;
    sqlx::query(
        "insert into live_media (document_id, sha256, mime, bytes) \
         values ($1, $2, 'image/png', convert_to(repeat('x', 268435456), 'UTF8'))",
    )
    .bind(doc.0)
    .bind([1u8; 32].as_slice())
    .execute(server.records_db().test_pool())
    .await
    .unwrap();
    let answer = put(&server, &ann, doc, &hex(b"more"), PNG, b"more").await;
    assert_eq!(answer.status(), StatusCode::INSUFFICIENT_STORAGE);
}

#[tokio::test]
async fn read_only_person_cannot_put() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let doc = document(&server, &ann).await;
    set_role(&server, &ann, doc, &bob, "viewer").await;
    let answer = put(&server, &bob, doc, &hex(b"no"), PNG, b"no").await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    let answer = get(&server, &ann, doc, &hex(b"no")).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
}

/// A room pass of `user`'s for `doc`, as DriveCraft gets one for a desktop editor.
async fn room_pass(server: &TestServer, user: &TestUser, doc: DocId) -> String {
    let verifier = format!("verifier-{}", Uuid::new_v4().simple());
    let code = server
        .records_db()
        .add_device_code(
            user.id,
            "A PC",
            &pkce_challenge(&verifier),
            "http://127.0.0.1:50321/",
        )
        .await
        .unwrap();
    let key: Value = reqwest::Client::new()
        .post(server.url("/api/sync/v1/keys"))
        .json(&json!({ "code": code, "verifier": verifier }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let key_id = key["id"].as_str().unwrap().parse().unwrap();
    server
        .records_db()
        .add_room_pass(doc, user.id, key_id, OffsetDateTime::now_utc())
        .await
        .unwrap()
}

#[tokio::test]
async fn room_pass_may_put_without_origin() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let doc = document(&server, &ann).await;
    let other = document(&server, &ann).await;
    let pass = room_pass(&server, &ann, doc).await;
    let bytes = b"from the desktop";
    let with_pass = |method: Method, doc: DocId| {
        reqwest::Client::new()
            .request(method, server.url(&path(doc, &hex(bytes))))
            .bearer_auth(&pass)
            .header(CONTENT_TYPE, PNG)
    };

    let answer = with_pass(Method::PUT, doc).body(bytes.to_vec()).send();
    assert_eq!(answer.await.unwrap().status(), StatusCode::NO_CONTENT);
    let answer = with_pass(Method::GET, doc).send().await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(answer.bytes().await.unwrap().as_ref(), bytes);
    let answer = with_pass(Method::PUT, other).body(bytes.to_vec()).send();
    assert_eq!(answer.await.unwrap().status(), StatusCode::FORBIDDEN);
    let answer = with_pass(Method::GET, other).send();
    assert_eq!(answer.await.unwrap().status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn other_documents_pictures_are_not_served() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let anns = document(&server, &ann).await;
    let bobs = document(&server, &bob).await;
    let bytes = b"private picture";
    let sha = hex(bytes);
    let answer = put(&server, &ann, anns, &sha, PNG, bytes).await;
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);
    let answer = get(&server, &bob, bobs, &sha).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    let answer = get(&server, &bob, anns, &sha).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
}
