//! Fast checks of watched SharePoint libraries (D143 to D147), against a real server, the fake
//! Graph and a database. The server peeks every 300 ms here, with 100 ms between peeks of one
//! tenant.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;

mod common;

use std::time::{Duration, Instant};

use collab_core::ids::NodeId;
use common::{
    Site, TestServer, TestUser, spawn_server_config, spawn_server_config_without_workers,
};
use fake_graph::{Config, FakeGraph, Spell};
use records::{AwayReason, NewGraphState, NewSource, SourceKind, SourceMode, SourceState};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::fast_check::{Peeked, peek};
use server::graph::GraphBases;
use server::source_sync::sync_once;
use time::OffsetDateTime;
use uuid::Uuid;

/// The server's `fast_check_every` and `fast_check_tenant_gap` in these tests.
const EVERY: Duration = Duration::from_millis(300);
const GAP: Duration = Duration::from_millis(100);

/// An open event stream.
struct Stream {
    response: reqwest::Response,
    buffer: String,
}

impl Stream {
    async fn open(server: &TestServer, user: &TestUser, library: NodeId) -> Stream {
        let response = server
            .http(Some(user))
            .get(server.url(&format!("/api/libraries/{}/events", library.0)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        Stream {
            response,
            buffer: String::new(),
        }
    }

    /// The next block of lines that is not a keep-alive comment, or `None` once `within` ran out
    /// or the stream ended.
    async fn event(&mut self, within: Duration) -> Option<String> {
        let end = Instant::now() + within;
        loop {
            if let Some(at) = self.buffer.find("\n\n") {
                let block = self.buffer[..at].to_owned();
                self.buffer.drain(..at + 2);
                if block.starts_with(':') {
                    continue;
                }
                return Some(block);
            }
            let left = end.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.response.chunk()).await {
                Ok(Ok(Some(bytes))) => self.buffer.push_str(&String::from_utf8_lossy(&bytes)),
                _ => return None,
            }
        }
    }
}

async fn wait_for_watchers(server: &TestServer, library: NodeId, count: usize) {
    let state = server.app_state().await;
    let end = Instant::now() + Duration::from_secs(3);
    while state.library_events().watchers(library) != count {
        assert!(
            Instant::now() < end,
            "watchers stayed at {}, wanted {count}",
            state.library_events().watchers(library)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn send(
    server: &TestServer,
    user: &TestUser,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = server.http(Some(user)).request(method, server.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

fn changed_text(library: NodeId) -> String {
    format!("event: changed\ndata: {{\"library\":\"{}\"}}", library.0)
}

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    state: AppState,
    library: NodeId,
    tenant: Uuid,
    approval: Uuid,
    drive: String,
    root: String,
}

impl Env {
    /// A server with workers (or without), the fake Graph with an empty library, a tenant, and
    /// the library connected in `mode`; with workers, also synced once.
    async fn open(workers: bool, mode: SourceMode) -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = if workers {
            spawn_server_config(|config| config.graph_test_bases = Some(bases)).await
        } else {
            spawn_server_config_without_workers(|config| config.graph_test_bases = Some(bases))
                .await
        };
        let admin = server.admin("Ada Admin").await;
        let state = server.app_state().await;
        let library = Site::library(&server).await;
        let drive = fake.add_drive("team", "Documents").unwrap();
        let root = fake.root_id(&drive).unwrap();
        let tenant = Uuid::new_v4();
        let config = fake.config();
        let (status, answer) = send(
            &server,
            &admin,
            Method::PUT,
            &format!("/api/settings/microsoft365/tenants/{tenant}"),
            Some(json!({
                "name": "Fake Org",
                "address": "fake.sharepoint.com",
                "client_id": config.client_id,
                "client_secret": config.secret,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let mut env = Env {
            server,
            fake,
            admin,
            state,
            library,
            tenant,
            approval: Uuid::nil(),
            drive,
            root,
        };
        env.approval = env.approve("Documents").await;
        env.connect(library, env.approval, mode).await;
        if workers {
            env.synced(library).await;
        }
        env
    }

    /// Approves the library `name` of the fake's site; the approval.
    async fn approve(&self, name: &str) -> Uuid {
        let (status, answer) = send(
            &self.server,
            &self.admin,
            Method::POST,
            "/api/settings/microsoft365/libraries",
            Some(json!({
                "tenant": self.tenant,
                "address": format!("https://fake.sharepoint.com/sites/team/{name}"),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer["id"].as_str().unwrap().parse().unwrap()
    }

    async fn connect(&self, library: NodeId, approval: Uuid, mode: SourceMode) {
        self.server
            .records_db()
            .connect_graph_source(
                &NewSource {
                    library,
                    kind: SourceKind::SharePoint,
                    owner: String::new(),
                    repo: String::new(),
                    branch: String::new(),
                    folder: String::new(),
                    location: None,
                    mode,
                    token: None,
                    poll_seconds: 120,
                    connected_by: self.admin.id,
                },
                &NewGraphState {
                    approval,
                    folder_id: None,
                    show_restricted: false,
                },
            )
            .await
            .unwrap();
    }

    /// A second library of another site, connected to the second drive `name` of the fake's
    /// site and synced; its drive id.
    async fn second_library(&self, name: &str) -> (NodeId, String) {
        let drive = self.fake.add_drive("team", name).unwrap();
        let approval = self.approve(name).await;
        let (status, site) = send(
            &self.server,
            &self.admin,
            Method::POST,
            "/api/sites",
            Some(json!({ "name": name })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{site}");
        let (_, page) = send(
            &self.server,
            &self.admin,
            Method::GET,
            &format!("/api/nodes/{}/children", site["id"].as_str().unwrap()),
            None,
        )
        .await;
        let library = NodeId(page["items"][0]["id"].as_str().unwrap().parse().unwrap());
        self.connect(library, approval, SourceMode::ReadOnly).await;
        self.synced(library).await;
        (library, drive)
    }

    /// Asks for an update of `library` ("Update now") and waits until it has synced.
    async fn synced(&self, library: NodeId) {
        let (status, body) = send(
            &self.server,
            &self.admin,
            Method::POST,
            &format!("/api/libraries/{}/source/sync", library.0),
            None,
        )
        .await;
        assert!(status.is_success(), "{status} {body}");
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let status = self.status(library).await;
            if status.state == SourceState::Ok && status.last_checked_at.is_some() {
                return;
            }
            assert!(Instant::now() < end, "the library did not sync");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn status(&self, library: NodeId) -> records::SourceStatus {
        self.server
            .records_db()
            .source_of(library)
            .await
            .unwrap()
            .unwrap()
            .1
    }

    /// Opens an event stream on `library` and waits until it is counted.
    async fn watch(&self, library: NodeId) -> Stream {
        let stream = Stream::open(&self.server, &self.admin, library).await;
        wait_for_watchers(&self.server, library, 1).await;
        stream
    }

    /// When the fake answered each request for the change feed of `drive`, and with what.
    fn delta_gets(&self, drive: &str) -> Vec<(Instant, u16)> {
        let mark = format!("/drives/{drive}/");
        self.fake
            .log()
            .iter()
            .filter(|entry| {
                entry.method == "GET"
                    && entry.path.ends_with("/delta")
                    && entry.path.contains(&mark)
            })
            .map(|entry| (entry.at, entry.status))
            .collect()
    }

    /// What a quiet peek must leave alone: the quiet count and delta link of the library's
    /// Graph state, and the time it was last checked.
    async fn stored(&self, library: NodeId) -> (i64, Option<String>, Option<OffsetDateTime>) {
        let (quiet, link): (i64, Option<String>) = sqlx::query_as(
            "select quiet_polls::bigint, delta_link from source_graph where library_id = $1",
        )
        .bind(library.0)
        .fetch_one(self.server.records_db().test_pool())
        .await
        .unwrap();
        (quiet, link, self.status(library).await.last_checked_at)
    }
}

#[tokio::test]
async fn a_change_reaches_a_watched_page_within_the_fast_interval() {
    let env = Env::open(true, SourceMode::ReadOnly).await;
    let mut stream = env.watch(env.library).await;
    env.fake
        .add_file(&env.drive, &env.root, "new.txt", b"fresh")
        .unwrap();
    let started = Instant::now();
    // Three intervals for the peek that finds it (one may have gone just before the file), and
    // a second for the sync it starts and the hub to tell the page.
    let end = started + 3 * EVERY + Duration::from_secs(1);
    let heard = loop {
        let left = end.saturating_duration_since(Instant::now());
        match stream.event(left).await {
            Some(text) if text == changed_text(env.library) => break started.elapsed(),
            Some(_) => {}
            None => panic!("no change heard within {:?}", end - started),
        }
    };
    assert!(heard < 3 * EVERY + Duration::from_secs(1), "{heard:?}");
}

#[tokio::test]
async fn quiet_peeks_write_nothing() {
    let env = Env::open(true, SourceMode::ReadOnly).await;
    // The sync that opened the library has finished all its writes.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = env.stored(env.library).await;
    assert!(before.1.is_some() && before.2.is_some());
    let gets = env.delta_gets(&env.drive).len();
    let _stream = env.watch(env.library).await;
    tokio::time::sleep(10 * EVERY).await;
    let peeked = env.delta_gets(&env.drive).len() - gets;
    assert!(peeked >= 5, "only {peeked} peeks in ten intervals");
    assert_eq!(env.stored(env.library).await, before);
}

#[tokio::test]
async fn status_shows_the_latest_peek() {
    let env = Env::open(true, SourceMode::ReadOnly).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let stored = env.status(env.library).await.last_checked_at.unwrap();
    let _stream = env.watch(env.library).await;
    let events = env.state.library_events();
    let end = Instant::now() + Duration::from_secs(3);
    while events.last_peek(env.library).is_none() {
        assert!(Instant::now() < end, "no peek was made");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let before = events.last_peek(env.library).unwrap();
    let (status, body) = send(
        &env.server,
        &env.admin,
        Method::GET,
        &format!("/api/libraries/{}/source", env.library.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let after = events.last_peek(env.library).unwrap();
    let shown = OffsetDateTime::parse(
        body["last_checked_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert!(shown > stored, "{shown} is not after {stored}");
    // To the second at least; the answer may be a peek newer than `before`.
    assert!(
        shown >= before - time::Duration::seconds(1),
        "{shown} {before}"
    );
    assert!(shown <= after, "{shown} {after}");
    // The stored time is untouched.
    assert_eq!(env.status(env.library).await.last_checked_at, Some(stored));
}

#[tokio::test]
async fn unwatched_library_is_not_peeked() {
    let env = Env::open(true, SourceMode::ReadOnly).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let gets = env.delta_gets(&env.drive).len();
    tokio::time::sleep(4 * EVERY).await;
    assert_eq!(env.delta_gets(&env.drive).len(), gets, "peeked unwatched");

    // Watched: the first peek comes at once.
    let stream = env.watch(env.library).await;
    tokio::time::sleep(EVERY).await;
    assert!(
        env.delta_gets(&env.drive).len() > gets,
        "no peek when watched"
    );

    // The last stream closes: the peeks stop.
    drop(stream);
    wait_for_watchers(&env.server, env.library, 0).await;
    tokio::time::sleep(EVERY).await;
    let gets = env.delta_gets(&env.drive).len();
    tokio::time::sleep(4 * EVERY).await;
    assert_eq!(
        env.delta_gets(&env.drive).len(),
        gets,
        "peeked after unwatch"
    );
}

#[tokio::test]
async fn a_peek_tells_a_change_from_a_quiet_feed() {
    let env = Env::open(false, SourceMode::ReadOnly).await;
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(peek(&env.state, env.library).await.unwrap(), Peeked::Quiet);
    env.fake
        .add_file(&env.drive, &env.root, "new.txt", b"fresh")
        .unwrap();
    assert_eq!(
        peek(&env.state, env.library).await.unwrap(),
        Peeked::Changed
    );
    // The peek keeps no link: it finds the change again until a sync has taken it.
    assert_eq!(
        peek(&env.state, env.library).await.unwrap(),
        Peeked::Changed
    );
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(peek(&env.state, env.library).await.unwrap(), Peeked::Quiet);
}

#[tokio::test]
async fn peek_skips_a_library_without_a_delta_link() {
    let env = Env::open(false, SourceMode::ReadOnly).await;
    // Connected, not read yet: no link.
    assert_eq!(
        peek(&env.state, env.library).await.unwrap(),
        Peeked::Skipped
    );
    assert!(env.delta_gets(&env.drive).is_empty());

    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    let pool = env.server.records_db();
    // Mid-walk: a cursor, and the link is kept from before (a walk begun again).
    sqlx::query("update source_graph set cursor = 'next' where library_id = $1")
        .bind(env.library.0)
        .execute(pool.test_pool())
        .await
        .unwrap();
    let gets = env.delta_gets(&env.drive).len();
    assert_eq!(
        peek(&env.state, env.library).await.unwrap(),
        Peeked::Skipped
    );
    // Resyncing: a cursor and no link.
    sqlx::query(
        "update source_graph set delta_link = null, resyncing = true where library_id = $1",
    )
    .bind(env.library.0)
    .execute(pool.test_pool())
    .await
    .unwrap();
    assert_eq!(
        peek(&env.state, env.library).await.unwrap(),
        Peeked::Skipped
    );
    assert_eq!(env.delta_gets(&env.drive).len(), gets, "a peek was made");
}

#[tokio::test]
async fn two_libraries_of_one_tenant_are_spaced() {
    let env = Env::open(true, SourceMode::ReadOnly).await;
    let (second, second_drive) = env.second_library("Plans").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _first_stream = env.watch(env.library).await;
    let _second_stream = env.watch(second).await;
    let started = Instant::now();
    tokio::time::sleep(10 * EVERY).await;
    let mut gets: Vec<Instant> = env
        .delta_gets(&env.drive)
        .into_iter()
        .chain(env.delta_gets(&second_drive))
        .map(|(at, _)| at)
        .filter(|at| *at >= started)
        .collect();
    gets.sort();
    assert!(gets.len() >= 8, "only {} peeks", gets.len());
    // Both libraries were peeked, and no two peeks were closer than the gap.
    assert!(
        env.delta_gets(&env.drive)
            .iter()
            .any(|(at, _)| *at >= started)
    );
    assert!(
        env.delta_gets(&second_drive)
            .iter()
            .any(|(at, _)| *at >= started)
    );
    for pair in gets.windows(2) {
        let apart = pair[1] - pair[0];
        assert!(apart >= GAP, "two peeks {apart:?} apart");
    }
}

#[tokio::test]
async fn a_throttled_tenant_pauses_its_fast_checks() {
    let env = Env::open(true, SourceMode::ReadOnly).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    env.fake.throttle(429, 1, Spell::Next(1));
    let _stream = env.watch(env.library).await;
    let end = Instant::now() + Duration::from_secs(3);
    let throttled = loop {
        if let Some((at, _)) = env
            .delta_gets(&env.drive)
            .into_iter()
            .find(|(_, status)| *status == 429)
        {
            break at;
        }
        assert!(Instant::now() < end, "the peek was never throttled");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    tokio::time::sleep(Duration::from_millis(1600)).await;
    let later: Vec<Instant> = env
        .delta_gets(&env.drive)
        .into_iter()
        .map(|(at, _)| at)
        .filter(|at| *at > throttled)
        .collect();
    let soonest = later
        .iter()
        .min()
        .copied()
        .expect("peeks went on after the wait");
    assert!(
        soonest - throttled >= Duration::from_secs(1),
        "a peek came {:?} after the 429",
        soonest - throttled
    );
}

#[tokio::test]
async fn an_away_library_is_not_peeked() {
    let env = Env::open(true, SourceMode::ReadOnly).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    env.server
        .records_db()
        .set_source_mode(env.library, SourceMode::ReadWrite)
        .await
        .unwrap();
    assert!(
        env.server
            .records_db()
            .set_away(
                env.library,
                AwayReason::Unreachable,
                OffsetDateTime::now_utc()
            )
            .await
            .unwrap()
    );
    let _stream = env.watch(env.library).await;
    tokio::time::sleep(EVERY).await;
    let gets = env.delta_gets(&env.drive).len();
    tokio::time::sleep(5 * EVERY).await;
    assert_eq!(
        env.delta_gets(&env.drive).len(),
        gets,
        "an away library was peeked"
    );
}

#[tokio::test]
async fn a_library_being_synced_is_not_peeked() {
    let env = Env::open(true, SourceMode::ReadOnly).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // A sync that has started and waits at the gate.
    let held = env.state.sources().hold_child_starts().await;
    let (status, body) = send(
        &env.server,
        &env.admin,
        Method::POST,
        &format!("/api/libraries/{}/source/sync", env.library.0),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    env.state.sources().wait_child_start().await;
    env.fake
        .add_file(&env.drive, &env.root, "new.txt", b"fresh")
        .unwrap();
    let mut stream = env.watch(env.library).await;
    let gets = env.delta_gets(&env.drive).len();
    tokio::time::sleep(5 * EVERY).await;
    assert_eq!(
        env.delta_gets(&env.drive).len(),
        gets,
        "a library being synced was peeked"
    );

    // The sync goes on and tells the page.
    drop(held);
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match stream.event(left).await {
            Some(text) if text == changed_text(env.library) => break,
            Some(_) => {}
            None => panic!("the sync told nothing"),
        }
    }
}

#[tokio::test]
async fn a_peek_answered_with_410_wakes_the_library() {
    let env = Env::open(true, SourceMode::ReadOnly).await;
    let checked = env.status(env.library).await.last_checked_at;
    assert!(env.fake.force_resync(&env.drive));
    let _stream = env.watch(env.library).await;
    // The 410 answers a peek, and the worker is woken (its own poll is two minutes away): the
    // library is synced again.
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let gone = env
            .delta_gets(&env.drive)
            .iter()
            .any(|(_, status)| *status == 410);
        if gone && env.status(env.library).await.last_checked_at > checked {
            break;
        }
        assert!(Instant::now() < end, "the 410 never woke the library");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
