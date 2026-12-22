//! Room passes (desktop co-editing, D434 to D436): the five-minute pass a PC gets, with its
//! device key, for the live room of one document.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::time::Duration;

use collab_core::ids::{ClientId, DocId, NodeId, Seq};
use common::live::FORMAT;
use common::{
    Site, TestServer, TestUser, enable_live_gridcraft, handshake_status, spawn_server,
    spawn_server_config,
};
use futures_util::{SinkExt, StreamExt};
use protocol::RemovedReason;
use protocol::live::{LiveBuild, LiveClientMsg, LiveServerMsg, LocalNo};
use records::{Principal, pkce_challenge};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, ORIGIN};
use uuid::Uuid;

/// The line the child process of [`pass_is_not_logged`] prints when its scenario ran through.
const DONE: &str = "room pass scenario done";

/// Sends one request as DriveCraft does: no cookie, no `Origin`, the key as a bearer token.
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
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, body)
}

/// Signs `user`'s PC `device` in: the key, and the key's id.
async fn key_for(site: &Site, user: &TestUser, device: &str) -> (String, Uuid) {
    let verifier = format!("verifier-{}", Uuid::new_v4().simple());
    let code = site
        .records_db()
        .add_device_code(
            user.id,
            device,
            &pkce_challenge(&verifier),
            "http://127.0.0.1:50321/",
        )
        .await
        .unwrap();
    let (status, body) = sync(
        site,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    (
        body["key"].as_str().unwrap().to_owned(),
        body["id"].as_str().unwrap().parse().unwrap(),
    )
}

async fn live_server() -> TestServer {
    spawn_server_config(enable_live_gridcraft).await
}

/// A workbook of `owner`'s: the document and the id of the library it is in.
async fn workbook(server: &Site, owner: &TestUser) -> (DocId, NodeId) {
    let doc = DocId(Uuid::new_v4());
    server.create_file_document(doc, owner).await;
    let facts = server
        .records_db()
        .sync_node_facts(&[NodeId(doc.0)])
        .await
        .unwrap();
    let library = facts[&NodeId(doc.0)].library.expect("in a library");
    (doc, library)
}

fn pass_path(library: NodeId, item: DocId) -> String {
    format!(
        "/api/sync/v1/libraries/{}/items/{}/room-pass",
        library.0, item.0
    )
}

async fn ask(server: &Site, key: &str, library: NodeId, item: DocId) -> (StatusCode, Value) {
    sync(
        server,
        Method::POST,
        &pass_path(library, item),
        Some(key),
        None,
    )
    .await
}

#[tokio::test]
async fn pass_is_issued_for_a_live_item() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (key, key_id) = key_for(&server, &ann, "Ann's laptop").await;

    let before = OffsetDateTime::now_utc();
    let (status, body) = ask(&server, &key, library, doc).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pass = body["pass"].as_str().unwrap();
    assert!(pass.starts_with("rp_") && pass.len() > 40);
    let origin = server.origin();
    let socket = origin.replacen("http", "ws", 1);
    assert_eq!(body["room_url"], format!("{socket}/ws/docs/{}", doc.0));
    assert_eq!(
        body["base_url"],
        format!("{origin}/api/docs/{}/live-base", doc.0)
    );
    assert_eq!(
        body["checkpoint_url"],
        format!("{origin}/api/docs/{}/live-checkpoint", doc.0)
    );
    assert_eq!(body["can_edit"], true);
    let expires = OffsetDateTime::parse(body["expires_at"].as_str().unwrap(), &Rfc3339).unwrap();
    let ahead = (expires - before).as_seconds_f64();
    assert!((295.0..=305.0).contains(&ahead), "{ahead}");

    // It names this document, this person and this key.
    let stored = server
        .records_db()
        .room_pass(pass, OffsetDateTime::now_utc())
        .await
        .unwrap()
        .expect("the pass is known");
    assert_eq!(
        (stored.doc, stored.user, stored.device_key),
        (doc, ann.id, key_id)
    );
}

#[tokio::test]
async fn pass_is_stored_hashed_and_ends_with_time_key_and_account() {
    let server = live_server().await;
    let root = server.admin("root").await;
    let ann = server.user("ann").await;
    let (doc, _) = workbook(&server, &ann).await;
    let (_, key_id) = key_for(&server, &ann, "Ann's laptop").await;
    let db = server.records_db();
    let now = OffsetDateTime::now_utc();
    let pass = db.add_room_pass(doc, ann.id, key_id, now).await.unwrap();

    let clear: i64 =
        sqlx::query_scalar("select count(*) from room_passes where hash = convert_to($1, 'UTF8')")
            .bind(&pass)
            .fetch_one(db.test_pool())
            .await
            .unwrap();
    assert_eq!(clear, 0);

    let later = |seconds| now + time::Duration::seconds(seconds);
    assert!(db.room_pass(&pass, later(299)).await.unwrap().is_some());
    assert!(db.room_pass(&pass, later(300)).await.unwrap().is_none());
    assert!(db.room_pass("rp_nothing", now).await.unwrap().is_none());

    db.set_disabled(root.id, ann.id, true).await.unwrap();
    assert!(db.room_pass(&pass, now).await.unwrap().is_none());
    db.set_disabled(root.id, ann.id, false).await.unwrap();

    assert!(db.remove_device_key(ann.id, key_id).await.unwrap());
    assert!(db.room_pass(&pass, now).await.unwrap().is_none());
}

#[tokio::test]
async fn pass_refused_when_live_editing_is_off() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (status, body) = ask(&server, &key, library, doc).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, json!({ "error": "not_live" }));
}

#[tokio::test]
async fn pass_refused_without_read_access() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (key, _) = key_for(&server, &bob, "Bob's PC").await;
    let (status, body) = ask(&server, &key, library, doc).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "not_found" }));
}

#[tokio::test]
async fn pass_refused_for_an_unknown_item() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    for (library, item) in [
        (library, DocId(Uuid::new_v4())),
        (NodeId(Uuid::new_v4()), doc),
        (library, DocId(library.0)),
    ] {
        let (status, body) = ask(&server, &key, library, item).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "not_found");
    }
}

#[tokio::test]
async fn read_only_person_gets_can_edit_false() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    server
        .records_db()
        .set_access(ann.id, doc, Principal::User(bob.id), Some("viewer"))
        .await
        .unwrap();
    let (key, _) = key_for(&server, &bob, "Bob's PC").await;
    let (status, body) = ask(&server, &key, library, doc).await;
    assert_eq!(status, StatusCode::OK, "{}", body["error"]);
    assert_eq!(body["can_edit"], false);
}

const ENGINE: &str = "engine-1";

/// A handshake for `doc`'s socket as desktop GridCraft makes it: a bearer pass, no cookie, no
/// `Origin`.
fn pass_request(
    server: &Site,
    doc: DocId,
    pass: &str,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut request = format!("ws://{}/ws/docs/{}", server.addr, doc.0)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {pass}")).unwrap(),
    );
    request
}

/// The socket a pass opens, joined to the live room as a desktop build.
async fn join_with_pass(server: &Site, doc: DocId, pass: &str) -> common::Socket {
    let (mut socket, _) = tokio::time::timeout(
        common::TIMEOUT,
        tokio_tungstenite::connect_async(pass_request(server, doc, pass)),
    )
    .await
    .expect("connect timed out")
    .unwrap();
    send_live(
        &mut socket,
        &LiveClientMsg::LiveJoin {
            client: ClientId(Uuid::new_v4()),
            protocol: protocol::live::LIVE_PROTOCOL,
            format: FORMAT.to_owned(),
            resume: None,
            seen: None,
            can_checkpoint: true,
            build: LiveBuild::Desktop,
            returning_through: None,
            engine: Some(ENGINE.to_owned()),
        },
    )
    .await;
    next_live(&mut socket, |message| {
        matches!(message, LiveServerMsg::LiveJoined { .. }).then_some(())
    })
    .await;
    socket
}

/// The join's catch-up, reported as done, so the room offers checkpoint tickets.
async fn report_caught_up(socket: &mut common::Socket) {
    let head = next_live(socket, |message| match message {
        LiveServerMsg::Catchup { head, .. } => Some(head),
        _ => None,
    })
    .await;
    send_live(socket, &LiveClientMsg::Heartbeat { seen: head }).await;
}

async fn send_live(socket: &mut common::Socket, message: &LiveClientMsg) {
    socket
        .send(Message::text(serde_json::to_string(message).unwrap()))
        .await
        .unwrap();
}

async fn next_live<T>(
    socket: &mut common::Socket,
    found: impl Fn(LiveServerMsg) -> Option<T>,
) -> T {
    tokio::time::timeout(common::TIMEOUT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Some(value) = found(serde_json::from_str(&text).unwrap()) {
                        return value;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended: {other:?}"),
            }
        }
    })
    .await
    .expect("message timed out")
}

/// Asks for a pass for `doc` with `user`'s new PC key.
async fn pass_for(
    server: &Site,
    user: &TestUser,
    library: NodeId,
    doc: DocId,
) -> (String, String, Uuid) {
    let (key, key_id) = key_for(server, user, "A PC").await;
    let (status, body) = ask(server, &key, library, doc).await;
    assert_eq!(status, StatusCode::OK, "{}", body["error"]);
    (body["pass"].as_str().unwrap().to_owned(), key, key_id)
}

async fn set_role(server: &Site, owner: &TestUser, doc: DocId, user: &TestUser, role: &str) {
    server
        .records_db()
        .set_access(owner.id, doc, Principal::User(user.id), Some(role))
        .await
        .unwrap();
}

/// A client that sends neither cookie nor `Origin`, only `pass`.
async fn with_pass(
    server: &Site,
    method: Method,
    path: &str,
    pass: &str,
    body: Vec<u8>,
) -> reqwest::Response {
    reqwest::Client::builder()
        .timeout(common::TIMEOUT)
        .build()
        .unwrap()
        .request(method, server.url(path))
        .bearer_auth(pass)
        .body(body)
        .send()
        .await
        .unwrap()
}

fn hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[tokio::test]
async fn pass_opens_the_room_socket_without_origin() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (pass, _, _) = pass_for(&server, &ann, library, doc).await;
    join_with_pass(&server, doc, &pass).await;
}

#[tokio::test]
async fn pass_for_another_document_is_refused() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (other, _) = workbook(&server, &ann).await;
    let (pass, _, _) = pass_for(&server, &ann, library, doc).await;
    assert_eq!(
        handshake_status(pass_request(&server, other, &pass)).await,
        403
    );
    let base = format!("/api/docs/{}/live-base?at=0", other.0);
    let answer = with_pass(&server, Method::GET, &base, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    let checkpoint = format!(
        "/api/docs/{}/live-checkpoint?ticket={}&at=1",
        other.0,
        Uuid::new_v4()
    );
    let answer = with_pass(&server, Method::PUT, &checkpoint, &pass, b"x".to_vec()).await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    let hash = format!("/api/docs/{}/live-checkpoint/hash", other.0);
    let answer = reqwest::Client::new()
        .post(server.url(&hash))
        .bearer_auth(&pass)
        .json(&json!({ "ticket": Uuid::new_v4(), "at": 1,
            "sha256": hex(b"a"), "session_sha256": hex(b"b") }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn expired_pass_is_refused() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let (doc, _) = workbook(&server, &ann).await;
    let (_, key_id) = key_for(&server, &ann, "Ann's laptop").await;
    // A pass issued 301 seconds ago.
    let issued = OffsetDateTime::now_utc() - time::Duration::seconds(301);
    let pass = server
        .records_db()
        .add_room_pass(doc, ann.id, key_id, issued)
        .await
        .unwrap();
    assert_eq!(
        handshake_status(pass_request(&server, doc, &pass)).await,
        401
    );
    let base = format!("/api/docs/{}/live-base?at=0", doc.0);
    let answer = with_pass(&server, Method::GET, &base, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
    let content = format!("/api/docs/{}/content", doc.0);
    let answer = with_pass(&server, Method::GET, &content, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
}

/// Uploads `bytes` as a new workbook of `user`'s into `library`.
async fn upload(
    server: &Site,
    user: &TestUser,
    library: NodeId,
    name: &str,
    bytes: &[u8],
) -> DocId {
    let response = server
        .http(Some(user))
        .post(server.url("/api/docs/upload"))
        .query(&[("parent", library.0.to_string().as_str()), ("name", name)])
        .body(bytes.to_vec())
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    DocId(body["id"].as_str().unwrap().parse().unwrap())
}

#[tokio::test]
async fn pass_reads_its_document_content() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let root = server.admin("root").await;
    let (_, library) = workbook(&server, &ann).await;
    let bytes = b"stored workbook bytes";
    let doc = upload(&server, &root, library, "Stored.xlsx", bytes).await;
    set_role(&server, &root, doc, &ann, "editor").await;
    let (pass, _, _) = pass_for(&server, &ann, library, doc).await;
    let content = format!("/api/docs/{}/content", doc.0);
    let answer = with_pass(&server, Method::GET, &content, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::OK);
    let tag = answer.headers()["x-sharecraft-revision"].clone();
    assert_eq!(answer.bytes().await.unwrap().as_ref(), bytes);

    // The revision the browser is told of can be asked for by name.
    let revision = tag.to_str().unwrap();
    let named = format!("{content}?revision={revision}");
    let answer = with_pass(&server, Method::GET, &named, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(answer.bytes().await.unwrap().as_ref(), bytes);

    // Reading only: the pass saves nothing.
    let answer = with_pass(&server, Method::PUT, &content, &pass, b"x".to_vec()).await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn pass_for_another_document_cannot_read_content() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let root = server.admin("root").await;
    let (doc, library) = workbook(&server, &ann).await;
    let other = upload(&server, &root, library, "Other.xlsx", b"other bytes").await;
    set_role(&server, &root, other, &ann, "editor").await;
    let (pass, _, _) = pass_for(&server, &ann, library, doc).await;
    let content = format!("/api/docs/{}/content", other.0);
    let answer = with_pass(&server, Method::GET, &content, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn pass_is_refused_when_access_is_gone_or_sync_is_off() {
    let server = live_server().await;
    let root = server.admin("root").await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    set_role(&server, &ann, doc, &bob, "editor").await;
    let (pass, _, _) = pass_for(&server, &bob, library, doc).await;
    let base = format!("/api/docs/{}/live-base?at=0", doc.0);
    let content = format!("/api/docs/{}/content", doc.0);

    let response = server
        .http(Some(&root))
        .put(server.url("/api/settings/sharing"))
        .json(&json!({ "desktop_sync": false }))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    assert_eq!(
        handshake_status(pass_request(&server, doc, &pass)).await,
        403
    );
    let answer = with_pass(&server, Method::GET, &base, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    let answer = with_pass(&server, Method::GET, &content, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        answer.json::<Value>().await.unwrap(),
        json!({ "error": "sync_off" })
    );
    let response = server
        .http(Some(&root))
        .put(server.url("/api/settings/sharing"))
        .json(&json!({ "desktop_sync": true }))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());

    server
        .records_db()
        .set_access(ann.id, doc, Principal::User(bob.id), None)
        .await
        .unwrap();
    assert_eq!(
        handshake_status(pass_request(&server, doc, &pass)).await,
        404
    );
    let answer = with_pass(&server, Method::GET, &base, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    let answer = with_pass(&server, Method::GET, &content, &pass, Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn pass_fetches_live_base_and_writes_checkpoint() {
    let server = spawn_server_config(|config| {
        enable_live_gridcraft(config);
        config.live_checkpoint_quiet = Duration::from_millis(50);
    })
    .await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    set_role(&server, &ann, doc, &bob, "editor").await;
    let (anns, _, _) = pass_for(&server, &ann, library, doc).await;
    let (bobs, _, _) = pass_for(&server, &bob, library, doc).await;
    let mut ann_socket = join_with_pass(&server, doc, &anns).await;
    report_caught_up(&mut ann_socket).await;
    let mut bob_socket = join_with_pass(&server, doc, &bobs).await;
    report_caught_up(&mut bob_socket).await;

    let base = format!("/api/docs/{}/live-base", doc.0);
    let answer = with_pass(
        &server,
        Method::GET,
        &format!("{base}?at=0"),
        &anns,
        Vec::new(),
    )
    .await;
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);

    send_live(
        &mut ann_socket,
        &LiveClientMsg::Entry {
            local: LocalNo(1),
            seen: Seq(0),
            format: FORMAT.to_owned(),
            payload: "one".to_owned(),
        },
    )
    .await;
    let (ticket, at) = next_live(&mut ann_socket, |message| match message {
        LiveServerMsg::CheckpointTicket { ticket, at, .. } => Some((ticket, at)),
        _ => None,
    })
    .await;
    let file = b"checkpoint workbook bytes";
    let answer = reqwest::Client::new()
        .put(server.url(&format!("/api/docs/{}/live-checkpoint", doc.0)))
        .bearer_auth(&anns)
        .query(&[("ticket", ticket.to_string()), ("at", at.0.to_string())])
        .header("x-sharecraft-session-data-length", 3)
        .body([b"ids".as_slice(), file].concat())
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::OK);

    let (verify, verify_at) = next_live(&mut bob_socket, |message| match message {
        LiveServerMsg::CheckpointTicket { ticket, at, .. } => Some((ticket, at)),
        _ => None,
    })
    .await;
    let answer = reqwest::Client::new()
        .post(server.url(&format!("/api/docs/{}/live-checkpoint/hash", doc.0)))
        .bearer_auth(&bobs)
        .json(&json!({ "ticket": verify, "at": verify_at.0,
            "sha256": hex(file), "session_sha256": hex(b"ids") }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::ACCEPTED);

    let answer = with_pass(
        &server,
        Method::GET,
        &format!("{base}?at={}", at.0),
        &anns,
        Vec::new(),
    )
    .await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(answer.bytes().await.unwrap().as_ref(), b"ids");
}

/// The checkpoint routes skip the `Origin` rule for a bearer request, so such a request must
/// never fall back to the cookie.
#[tokio::test]
async fn junk_bearer_with_a_valid_cookie_and_no_origin_is_refused() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let (doc, _) = workbook(&server, &ann).await;
    let checkpoint = server.url(&format!(
        "/api/docs/{}/live-checkpoint?ticket={}&at=1",
        doc.0,
        Uuid::new_v4()
    ));
    let answer = reqwest::Client::new()
        .put(&checkpoint)
        .header(reqwest::header::COOKIE, &ann.cookie)
        .bearer_auth("x")
        .body("bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
}

/// Each request is also malformed in a way an editor would be told of with `400`, so the `403`
/// is the refusal of the viewer.
#[tokio::test]
async fn viewers_pass_cannot_write_a_checkpoint_or_a_hash() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    set_role(&server, &ann, doc, &bob, "viewer").await;
    let (anns, _, _) = pass_for(&server, &ann, library, doc).await;
    let (bobs, _, _) = pass_for(&server, &bob, library, doc).await;
    let _room = join_with_pass(&server, doc, &anns).await;

    let checkpoint = server.url(&format!(
        "/api/docs/{}/live-checkpoint?ticket={}&at=1",
        doc.0,
        Uuid::new_v4()
    ));
    let hash = server.url(&format!("/api/docs/{}/live-checkpoint/hash", doc.0));
    for (pass, expected) in [
        (&anns, StatusCode::BAD_REQUEST),
        (&bobs, StatusCode::FORBIDDEN),
    ] {
        let answer = reqwest::Client::new()
            .put(&checkpoint)
            .bearer_auth(pass)
            .header("x-sharecraft-session-data-length", "junk")
            .body("bytes")
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), expected);
        let answer = reqwest::Client::new()
            .post(&hash)
            .bearer_auth(pass)
            .json(&json!({ "ticket": Uuid::new_v4(), "at": 1,
                "sha256": "junk", "session_sha256": "junk" }))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), expected);
    }
}

/// Every way a PC's key is removed closes the room connections its passes opened.
#[tokio::test]
async fn removing_the_key_closes_its_room_connection() {
    let server = live_server().await;
    let root = server.admin("root").await;
    for way in ["own", "admin", "itself", "sign-out", "password"] {
        let ann = server.user(way).await;
        let (doc, library) = workbook(&server, &ann).await;
        let (pass, key, key_id) = pass_for(&server, &ann, library, doc).await;
        let mut socket = join_with_pass(&server, doc, &pass).await;
        let status = match way {
            "own" => server
                .http(Some(&ann))
                .delete(server.url(&format!("/api/me/devices/{key_id}")))
                .send()
                .await
                .unwrap()
                .status(),
            "admin" => server
                .http(Some(&root))
                .delete(server.url(&format!("/api/users/{}/devices/{key_id}", ann.id.0)))
                .send()
                .await
                .unwrap()
                .status(),
            "itself" => {
                sync(
                    &server,
                    Method::DELETE,
                    "/api/sync/v1/keys/current",
                    Some(&key),
                    None,
                )
                .await
                .0
            }
            "sign-out" => server
                .http(Some(&root))
                .post(server.url(&format!("/api/admin/users/{}/sign-out", ann.id.0)))
                .send()
                .await
                .unwrap()
                .status(),
            _ => server
                .http(Some(&root))
                .post(server.url(&format!("/api/admin/users/{}/password", ann.id.0)))
                .json(&json!({ "password": "a new long password 1" }))
                .send()
                .await
                .unwrap()
                .status(),
        };
        assert!(status.is_success(), "{way}: {status}");
        let reason = tokio::time::timeout(Duration::from_secs(2), async {
            next_live(&mut socket, |message| match message {
                LiveServerMsg::Removed { reason } => Some(reason),
                _ => None,
            })
            .await
        })
        .await
        .unwrap_or_else(|_| panic!("{way}: not removed within 2 s"));
        assert_eq!(reason, RemovedReason::SignedOut, "{way}");
    }
}

/// The cookie rule is unchanged by passes: another origin's page is refused.
#[tokio::test]
async fn cookie_socket_still_needs_same_origin() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let (doc, _) = workbook(&server, &ann).await;
    let path = format!("/ws/docs/{}", doc.0);
    let mut request = common::ws_request(server.addr, &path, Some(&ann.cookie));
    request
        .headers_mut()
        .insert(ORIGIN, HeaderValue::from_static("http://elsewhere.example"));
    assert_eq!(handshake_status(request).await, 403);
    let request = common::ws_request(server.addr, &path, Some(&ann.cookie));
    assert_eq!(handshake_status(request).await, 101);
}

#[tokio::test]
async fn pass_member_loses_edit_when_access_drops_to_read() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    set_role(&server, &ann, doc, &bob, "editor").await;
    let (pass, _, _) = pass_for(&server, &bob, library, doc).await;
    let mut socket = join_with_pass(&server, doc, &pass).await;
    let response = server
        .http(Some(&ann))
        .put(server.url(&format!("/api/docs/{}/access", doc.0)))
        .json(&json!({ "email": bob.email, "role": "viewer" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let can_edit = next_live(&mut socket, |message| match message {
        LiveServerMsg::Access { can_edit } => Some(can_edit),
        _ => None,
    })
    .await;
    assert!(!can_edit);
}

/// Runs [`logging_scenario`] in a child process of this test binary, so the server's log lines
/// are captured, and scans everything the child wrote for a pass.
#[test]
fn pass_is_not_logged() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "logging_scenario",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .output()
        .unwrap();
    let mut written = String::from_utf8_lossy(&output.stdout).into_owned();
    written.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(!written.contains("rp_"), "a pass is in the output");
    assert!(
        output.status.success() && written.contains(DONE),
        "the scenario failed:\n{written}"
    );
}

/// A pass issued and refused. Run only by [`pass_is_not_logged`].
#[tokio::test]
#[ignore = "run in a child process by pass_is_not_logged"]
async fn logging_scenario() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (anns, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (bobs, _) = key_for(&server, &bob, "Bob's PC").await;
    let (status, _) = ask(&server, &anns, library, doc).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = ask(&server, &bobs, library, doc).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    println!("{DONE}");
}
