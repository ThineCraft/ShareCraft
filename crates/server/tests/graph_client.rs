//! The Graph client against the fake Graph (in-process, on 127.0.0.1): app-only tokens,
//! throttling and retries, safe links and downloads, delta, item parsing, and the tenant lookup.
//! No request leaves the machine and every credential here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;

use std::time::{Duration, Instant};

use fake_graph::{AwayMode, Config, FakeGraph, FakeSettings, Spell};
use records::GraphKind;
use serde_json::json;
use server::graph::{
    DeltaPage, DownloadUrl, Graph, GraphBases, GraphError, SIMPLE_UPLOAD_MAX, StrictSetting,
    Target, UPLOAD_PIECE, UploadBody, http_client, parse_item,
};
use server::graph_auth::{AppTokens, sharepoint_tenant};
use server::quickxor::QuickXor;
use server::secrets::Secret;

const HOST: &str = "fake.sharepoint.com";

fn bases(fake: &FakeGraph) -> GraphBases {
    GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).expect("loopback bases")
}

fn tokens_with(fake: &FakeGraph, secret: &str) -> AppTokens {
    let config = fake.config();
    AppTokens::new(
        &bases(fake),
        &config.tenant_id,
        &config.client_id,
        Secret::new(secret),
    )
}

fn tokens(fake: &FakeGraph) -> AppTokens {
    tokens_with(fake, &fake.config().secret)
}

/// A client with short back-offs, so retries do not take a minute.
fn graph(fake: &FakeGraph) -> Graph {
    graph_with(fake, tokens(fake))
}

fn graph_with(fake: &FakeGraph, tokens: AppTokens) -> Graph {
    Graph::new(http_client().unwrap(), bases(fake), HOST, tokens)
        .unwrap()
        .with_retries(3, Duration::from_millis(20))
}

fn library(fake: &FakeGraph) -> (String, String) {
    let drive = fake.add_drive("team", "Documents").unwrap();
    let root = fake.root_id(&drive).unwrap();
    (drive, root)
}

/// How many requests the fake answered for `path` (any method).
fn hits(fake: &FakeGraph, path: &str) -> usize {
    fake.log().iter().filter(|e| e.path == path).count()
}

// ---- tokens ------------------------------------------------------------------------------------

#[tokio::test]
async fn token_is_cached_and_renewed_before_expiry() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, _) = library(&fake);
    let g = graph(&fake);
    for _ in 0..3 {
        g.drive(&drive).await.unwrap();
    }
    assert_eq!(fake.seen().token_requests, 1, "one token for an hour");

    // A token with less than five minutes left is renewed before it is used, even though the
    // service would still take it.
    fake.set_token_lifetime(Duration::from_secs(299));
    let fresh = graph(&fake);
    let before = fake.seen().token_requests;
    fresh.drive(&drive).await.unwrap();
    fresh.drive(&drive).await.unwrap();
    assert_eq!(fake.seen().token_requests - before, 2);
    assert_eq!(fake.seen().token_failures, 0);
}

#[tokio::test]
async fn unauthorized_renews_once_then_fails() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, _) = library(&fake);
    let g = graph(&fake);
    g.drive(&drive).await.unwrap();
    assert_eq!(fake.seen().token_requests, 1);

    // The service forgets every token: one 401, one renewal, one retry that works.
    fake.expire_tokens();
    g.drive(&drive).await.unwrap();
    assert_eq!(fake.seen().token_requests, 2);

    // Tokens that are dead on arrival: renewed once, then the 401 is the answer.
    fake.set_token_lifetime(Duration::ZERO);
    fake.expire_tokens();
    let path = format!("/v1.0/drives/{drive}");
    let before = hits(&fake, &path);
    let err = g.drive(&drive).await.unwrap_err();
    assert_eq!(err, GraphError::Unauthorized);
    assert_eq!(hits(&fake, &path) - before, 2, "one try and one retry");
}

#[tokio::test]
async fn wrong_secret_is_a_plain_error() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, _) = library(&fake);
    let wrong = "not-the-right-secret-123";
    let g = graph_with(&fake, tokens_with(&fake, wrong));
    let err = g.drive(&drive).await.unwrap_err();
    assert_eq!(err, GraphError::Unauthorized);
    let text = err.to_string();
    assert!(!text.contains("AADSTS"), "{text}");
    assert!(!text.contains(wrong), "{text}");
    assert!(text.ends_with('.'), "a plain sentence: {text}");
    assert_eq!(
        fake.seen().token_failures,
        1,
        "a refused secret is not retried"
    );
    assert_eq!(hits(&fake, &format!("/v1.0/drives/{drive}")), 0);
}

// ---- throttling and retries --------------------------------------------------------------------

#[tokio::test]
async fn retry_after_is_honoured_and_holds_other_requests() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, _) = library(&fake);
    let g = graph(&fake);
    g.drive(&drive).await.unwrap(); // the token first: the throttle answers every request
    let path = format!("/v1.0/drives/{drive}");

    fake.throttle(429, 1, Spell::Next(1));
    let start = Instant::now();
    let first = async {
        g.drive(&drive).await.unwrap();
        start.elapsed()
    };
    let second = async {
        // Sent once the first has been told to wait.
        while !fake.log().iter().any(|e| e.status == 429) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        g.drive(&drive).await.unwrap();
        start.elapsed()
    };
    let (a, b) = tokio::join!(first, second);
    assert!(a >= Duration::from_millis(950), "the first waited {a:?}");
    assert!(
        b >= Duration::from_millis(950),
        "the second was held too: {b:?}"
    );
    let statuses: Vec<u16> = fake
        .log()
        .iter()
        .filter(|e| e.path == path)
        .map(|e| e.status)
        .collect();
    assert_eq!(statuses, [200, 429, 200, 200]);
    assert_eq!(g.stats().throttled, 1);
}

#[tokio::test]
async fn long_retry_after_returns_throttled() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, _) = library(&fake);
    let g = graph(&fake);
    g.drive(&drive).await.unwrap();
    let path = format!("/v1.0/drives/{drive}");

    fake.throttle(503, 120, Spell::Next(1));
    let start = Instant::now();
    let err = g.drive(&drive).await.unwrap_err();
    assert_eq!(
        err,
        GraphError::Throttled {
            retry_after: Duration::from_secs(120)
        }
    );
    assert!(start.elapsed() < Duration::from_secs(5), "no sleeping");

    // Every other request of this app is held too, and says so at once without being sent.
    let before = hits(&fake, &path);
    let err = g.drive(&drive).await.unwrap_err();
    match err {
        GraphError::Throttled { retry_after } => {
            assert!(retry_after > Duration::from_secs(100), "{retry_after:?}");
        }
        other => panic!("expected Throttled, got {other:?}"),
    }
    assert_eq!(hits(&fake, &path), before);
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn server_errors_back_off_and_give_up() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, _) = library(&fake);
    let g = graph(&fake);
    g.drive(&drive).await.unwrap();
    let path = format!("/v1.0/drives/{drive}");
    let before = hits(&fake, &path);

    fake.throttle(500, 0, Spell::Next(100));
    let start = Instant::now();
    let err = g.drive(&drive).await.unwrap_err();
    assert!(matches!(err, GraphError::Failed(_)), "{err:?}");
    assert_eq!(
        hits(&fake, &path) - before,
        3,
        "three attempts, then it gives up"
    );
    // Two back-offs from 20 ms, doubling: at least 40 + 80 ms.
    assert!(start.elapsed() >= Duration::from_millis(120));
    assert_eq!(g.stats().retries, 2);

    // A server error that clears is retried into a success.
    fake.throttle(502, 0, Spell::Next(1));
    g.drive(&drive).await.unwrap();

    // A server that cannot be reached at all is Offline.
    let mut gone = FakeGraph::start(Config::default()).unwrap();
    let lost = graph(&gone);
    gone.stop();
    drop(gone);
    assert_eq!(lost.drive("b!any").await.unwrap_err(), GraphError::Offline);
}

// ---- links and downloads -----------------------------------------------------------------------

#[tokio::test]
async fn foreign_next_link_is_refused() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, _) = library(&fake);
    let g = graph(&fake);
    let port = fake.graph_addr().port();
    for link in [
        format!("https://evil.example.com/v1.0/drives/{drive}/root/delta?token=t1"),
        format!("http://127.0.0.2:{port}/v1.0/drives/{drive}/root/delta?token=t1"),
        format!("http://127.0.0.1:1/v1.0/drives/{drive}/root/delta?token=t1"),
        format!("https://127.0.0.1:{port}/v1.0/drives/{drive}/root/delta?token=t1"),
        format!("http://localhost:{port}/v1.0/drives/{drive}/root/delta?token=t1"),
        "not a link".to_owned(),
    ] {
        let err = g.delta(&drive, Some(&link)).await.unwrap_err();
        assert!(matches!(err, GraphError::Failed(_)), "{link}: {err:?}");
        assert!(!err.to_string().contains("evil"), "{err}");
    }
    // Refused before any token was asked for or anything was sent.
    assert_eq!(fake.seen().token_requests, 0);
    assert!(fake.log().is_empty());
}

#[tokio::test]
async fn download_url_on_another_host_is_refused() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let g = graph(&fake);
    for address in [
        "https://evil.example.com/download/x",
        "https://other.sharepoint.com/download/x",
        "https://fake.sharepoint.com.evil.example.com/download/x",
        "https://fake-admin.sharepoint.com/download/x",
        "http://fake.sharepoint.com/download/x",
        "https://user:pw@fake.sharepoint.com/download/x",
        "http://localhost:80/download/x",
        "http://127.0.0.2:80/download/x",
        "ftp://fake.sharepoint.com/download/x",
    ] {
        let url = DownloadUrl::parse(address).unwrap();
        let err = g.open_download(&url).await.unwrap_err();
        assert!(matches!(err, GraphError::Failed(_)), "{address}: {err:?}");
        assert!(!err.to_string().contains("download/x"), "{err}");
    }
    assert!(fake.log().is_empty(), "nothing was fetched");

    // The tenant's own hosts pass the check, and with loopback bases the fake's download port.
    for address in [
        "https://fake.sharepoint.com/sites/team/_layouts/15/download.aspx?x=1",
        "https://FAKE-MY.sharepoint.com/personal/x/download.aspx",
        &format!("{}/download/x", fake.download_base()),
    ] {
        assert!(
            g.download_allowed(&DownloadUrl::parse(address).unwrap()),
            "{address}"
        );
    }
    // With the production bases, a loopback address is not a download host.
    let production = Graph::new(
        http_client().unwrap(),
        GraphBases::production().unwrap(),
        HOST,
        tokens(&fake),
    )
    .unwrap();
    let loopback = DownloadUrl::parse(&format!("{}/download/x", fake.download_base())).unwrap();
    assert!(!production.download_allowed(&loopback));
    assert!(
        production.download_allowed(&DownloadUrl::parse("https://fake.sharepoint.com/x").unwrap())
    );
    let _ = (drive, root);
}

#[tokio::test]
async fn download_sends_no_token() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let file = fake
        .add_file(&drive, &root, "a.txt", b"hello sharepoint")
        .unwrap();
    let g = graph(&fake);
    let (item, url) = g.item(&drive, &file).await.unwrap();
    assert_eq!(item.name, "a.txt");
    assert_eq!(item.kind, GraphKind::File);
    let url = url.expect("a download address");
    let response = g.open_download(&url).await.unwrap();
    let bytes = response.bytes().await.unwrap();
    assert_eq!(&bytes[..], b"hello sharepoint");
    let seen = fake.seen();
    assert_eq!(seen.downloads, 1);
    assert_eq!(seen.download_token_faults, 0);

    // A folder has no download address.
    let (_, none) = g.item(&drive, &root).await.unwrap();
    assert!(none.is_none());
}

// ---- delta and items ---------------------------------------------------------------------------

#[tokio::test]
async fn delta_410_is_resync() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    fake.add_file(&drive, &root, "a.txt", b"a").unwrap();
    fake.set_page_size(1);
    let g = graph(&fake);

    let mut link: Option<String> = None;
    let mut names = Vec::new();
    let delta_link = loop {
        let page: DeltaPage = g.delta(&drive, link.as_deref()).await.unwrap();
        names.extend(page.items.iter().map(|i| i.name.clone()));
        match (page.next_link, page.delta_link) {
            (Some(next), _) => link = Some(next),
            (None, Some(done)) => break done,
            (None, None) => panic!("a page with neither link"),
        }
    };
    assert_eq!(names, ["root", "a.txt"]);

    fake.force_resync(&drive);
    let err = g.delta(&drive, Some(&delta_link)).await.unwrap_err();
    assert_eq!(err, GraphError::Resync);

    // The root as its own request.
    let top = g.root(&drive).await.unwrap();
    assert!(top.is_root);
    assert_eq!(top.id, root);
}

#[test]
fn parse_item_kinds_flags_and_own_permissions() {
    // DriveCraft's reads_files_folders_and_deletions, ported.
    let file = json!({
        "id": "F1", "name": "Report.docx", "size": 1234,
        "eTag": "\"{A},2\"", "cTag": "\"c:{A},3\"",
        "parentReference": { "id": "P1", "driveId": "D" },
        "file": { "hashes": { "quickXorHash": "abc=" } },
        "fileSystemInfo": { "lastModifiedDateTime": "2026-01-02T03:04:05Z" },
        "lastModifiedBy": { "user": { "displayName": "Ada Lovelace" } },
        "publication": { "level": "checkout", "checkedOutBy": { "user": { "displayName": "Grace Hopper" } } }
    });
    let it = parse_item(&file).unwrap();
    assert_eq!(it.kind, GraphKind::File);
    assert_eq!(it.size, 1234);
    assert_eq!(it.parent_id.as_deref(), Some("P1"));
    assert_eq!(it.etag.as_deref(), Some("\"{A},2\""));
    assert_eq!(it.quick_xor.as_deref(), Some("abc="));
    assert_eq!(it.mtime_ns, Some(1_767_323_045_000_000_000));
    assert_eq!(it.modified_by.as_deref(), Some("Ada Lovelace"));
    assert_eq!(it.checked_out_by.as_deref(), Some("Grace Hopper"));
    assert!(!it.flagged && !it.deleted && !it.is_root && !it.own_permissions);

    let plain = parse_item(&json!({ "id": "Q", "name": "q.txt", "file": {},
        "publication": { "level": "published" } }))
    .unwrap();
    assert_eq!(plain.checked_out_by, None);
    assert_eq!(plain.modified_by, None);

    let root = parse_item(
        &json!({ "id": "R", "name": "root", "root": {}, "folder": {},
        "parentReference": { "driveId": "D" } }),
    )
    .unwrap();
    assert!(root.is_root && root.parent_id.is_none());
    assert_eq!(root.kind, GraphKind::Folder);

    let gone = parse_item(&json!({ "id": "X", "deleted": { "state": "deleted" } })).unwrap();
    assert!(gone.deleted);

    let infected = parse_item(
        &json!({ "id": "M", "name": "bad.pdf", "file": {}, "malware": { "description": "x" } }),
    )
    .unwrap();
    assert!(infected.flagged, "flagged files are hidden, not downloaded");
    assert_eq!(infected.kind, GraphKind::File);

    let notebook = parse_item(
        &json!({ "id": "N", "name": "Notes", "package": { "type": "oneNote" }, "folder": {} }),
    )
    .unwrap();
    assert_eq!(notebook.kind, GraphKind::Package);

    assert!(parse_item(&json!({ "name": "no id" })).is_none());

    // DriveCraft's a_sharing_facet_marks_permissions_of_its_own, ported.
    let restricted =
        parse_item(&json!({ "id": "H", "name": "HR", "folder": {}, "shared": {} })).unwrap();
    assert!(
        restricted.own_permissions,
        "an empty facet still starts a permission hierarchy"
    );
    let shared = parse_item(
        &json!({ "id": "S", "name": "x.docx", "file": {}, "shared": { "scope": "users" } }),
    )
    .unwrap();
    assert!(shared.own_permissions);
    let plain = parse_item(&json!({ "id": "P", "name": "y.docx", "file": {} })).unwrap();
    assert!(!plain.own_permissions);
    let root =
        parse_item(&json!({ "id": "R", "name": "root", "root": {}, "folder": {}, "shared": {} }))
            .unwrap();
    assert!(
        !root.own_permissions,
        "the top folder is where everything starts; it is never left out"
    );
}

#[tokio::test]
async fn delta_reads_packages_flags_and_own_permissions_from_the_fake() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let drive = fake.add_sample_library(3).unwrap();
    let g = graph(&fake);
    let mut items = Vec::new();
    let mut link: Option<String> = None;
    loop {
        let page = g.delta(&drive, link.as_deref()).await.unwrap();
        items.extend(page.items);
        match page.next_link {
            Some(next) => link = Some(next),
            None => break,
        }
    }
    let by_name = |name: &str| items.iter().find(|i| i.name == name).unwrap();
    assert_eq!(by_name("Team notebook").kind, GraphKind::Package);
    assert!(by_name("flagged.pdf").flagged);
    assert!(
        by_name("Restricted").own_permissions,
        "Prefer: hierarchicalsharing was sent"
    );
    assert!(!by_name("private.txt").own_permissions);
    assert_eq!(
        by_name("file-0001.txt").modified_by.as_deref(),
        Some("Fake Editor")
    );
    assert!(by_name("file-0001.txt").quick_xor.is_some());
}

#[tokio::test]
async fn resolve_library_by_address_gives_the_site_key() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, _) = library(&fake);
    let g = graph(&fake);
    let site = fake_site_key(&fake, &g).await;
    for address in [
        "https://fake.sharepoint.com/sites/team/Documents",
        "https://fake.sharepoint.com/sites/team/Documents/Forms/AllItems.aspx?viewid=1",
        "https://fake.sharepoint.com/:f:/r/sites/team/Documents?csf=1",
    ] {
        let (info, key) = g.resolve_library(address).await.unwrap();
        assert_eq!(info.id, drive, "{address}");
        assert_eq!(info.name, "Documents");
        assert_eq!(key, site);
    }
    // Under Sites.Selected /shares may be refused: the site's drive list is used instead.
    fake.revoke("team");
    assert_eq!(
        g.resolve_library("https://fake.sharepoint.com/sites/team/Documents")
            .await
            .unwrap_err(),
        GraphError::Forbidden
    );
    fake.grant("team");

    for refused in [
        "http://fake.sharepoint.com/sites/team/Documents",
        "https://other.sharepoint.com/sites/team/Documents",
        "https://fake.sharepoint.us/sites/team/Documents",
    ] {
        let err = g.resolve_library(refused).await.unwrap_err();
        assert!(matches!(err, GraphError::Failed(_)), "{refused}: {err:?}");
    }
    let err = g
        .resolve_library("https://fake.sharepoint.com/sites/team/NoSuchLibrary")
        .await
        .unwrap_err();
    assert!(
        !err.to_string().contains("Documents"),
        "no list echoed: {err}"
    );
}

/// The site key the fake gives its one site, as `host,siteId,webId`.
async fn fake_site_key(fake: &FakeGraph, g: &Graph) -> String {
    let _ = g;
    let config = fake.config();
    let client = http_client().unwrap();
    let token = tokens(fake).token(&client, false).await.unwrap();
    let url = format!(
        "{}/v1.0/sites/{}:/sites/{}:",
        fake.graph_base(),
        config.host,
        config.site
    );
    let body = client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    value["id"].as_str().unwrap().to_owned()
}

// ---- the tenant from an address ----------------------------------------------------------------

#[tokio::test]
async fn tenant_from_realm_and_from_openid() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let client = http_client().unwrap();
    let want = fake.config().tenant_id;
    for address in [
        "fake.sharepoint.com",
        "https://fake.sharepoint.com/sites/team/Documents",
        "fake-my.sharepoint.com",
        "fake",
    ] {
        let found = sharepoint_tenant(&client, &bases(&fake), address)
            .await
            .unwrap();
        assert_eq!(found, want, "{address}");
    }
    assert!(hits(&fake, "/_vti_bin/client.svc") >= 1);

    // Without a realm, the organisation's onmicrosoft.com OpenID configuration names it.
    fake.set_realm(false);
    let found = sharepoint_tenant(&client, &bases(&fake), "fake.sharepoint.com")
        .await
        .unwrap();
    assert_eq!(found, want);
    assert_eq!(
        hits(
            &fake,
            "/fake.onmicrosoft.com/v2.0/.well-known/openid-configuration"
        ),
        1
    );
    // An organisation nobody knows is a plain error.
    let err = sharepoint_tenant(&client, &bases(&fake), "nobody.sharepoint.com")
        .await
        .unwrap_err();
    assert!(matches!(err, GraphError::Failed(_)), "{err:?}");
}

#[tokio::test]
async fn national_clouds_are_refused() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let client = http_client().unwrap();
    for address in [
        "contoso.sharepoint.us",
        "https://contoso.sharepoint.de/sites/x",
        "contoso.sharepoint.cn",
        "files.example.com",
        "",
        "not an address",
        "contoso..sharepoint.com",
    ] {
        let err = sharepoint_tenant(&client, &bases(&fake), address)
            .await
            .unwrap_err();
        assert!(matches!(err, GraphError::Failed(_)), "{address}: {err:?}");
    }
    let us = sharepoint_tenant(&client, &bases(&fake), "contoso.sharepoint.us")
        .await
        .unwrap_err()
        .to_string();
    assert!(us.contains("worldwide"), "{us}");
    assert!(fake.log().is_empty(), "refused before any request");
    // A Graph client is for a SharePoint host of the worldwide cloud only.
    for host in ["contoso.sharepoint.us", "files.example.com"] {
        assert!(Graph::new(http_client().unwrap(), bases(&fake), host, tokens(&fake)).is_err());
    }
}

// ---- secrets stay secret -----------------------------------------------------------------------

#[tokio::test]
async fn no_secret_or_token_in_errors_or_debug() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let file = fake.add_file(&drive, &root, "a.txt", b"a").unwrap();
    let secret = fake.config().secret;
    let client = http_client().unwrap();
    let app = tokens(&fake);
    let token = app.token(&client, false).await.unwrap();
    let shown = format!("{app:?}");
    assert!(shown.contains("[hidden]"), "{shown}");
    assert!(
        !shown.contains(&secret) && !shown.contains(&token),
        "{shown}"
    );

    let g = graph(&fake);
    let (_, url) = g.item(&drive, &file).await.unwrap();
    let url = url.unwrap();
    assert!(!format!("{url:?}").contains("sig"), "no address in Debug");
    let page = g.delta(&drive, None).await.unwrap();
    let delta_link = page.delta_link.clone().unwrap();
    let shown = format!("{g:?} {page:?}");
    assert!(!shown.contains(&secret), "{shown}");
    assert!(
        !shown.contains(&delta_link),
        "no delta link in Debug: {shown}"
    );
    assert!(!shown.contains("fake-token-"), "no token in Debug: {shown}");

    // Errors carry no secret, token, link or response text.
    let wrong = graph_with(&fake, tokens_with(&fake, "wrong-secret-xyz"));
    let mut errors = vec![wrong.drive(&drive).await.unwrap_err()];
    errors.push(g.item(&drive, "01NOSUCHITEM").await.unwrap_err());
    let evil = DownloadUrl::parse("https://evil.example.com/x?sig=abc123").unwrap();
    errors.push(g.open_download(&evil).await.unwrap_err());
    errors.push(
        g.delta(&drive, Some("https://evil.example.com/x?token=t1"))
            .await
            .unwrap_err(),
    );
    for err in errors {
        for text in [err.to_string(), format!("{err:?}")] {
            for hidden in [
                secret.as_str(),
                "wrong-secret-xyz",
                token.as_str(),
                "AADSTS",
                "itemNotFound",
                "evil",
            ] {
                assert!(!text.contains(hidden), "{text:?} contains {hidden:?}");
            }
            assert!(
                !url.appears_in(&text),
                "the download address shows in {text:?}"
            );
        }
    }
}

#[tokio::test]
async fn download_address_and_response_never_print_their_token() {
    let url = DownloadUrl::parse("https://fake.sharepoint.com/dl/f.bin?tempauth=SECRETTOKEN&x=1")
        .unwrap();
    let shown = format!("{url:?}");
    assert!(
        !shown.contains("SECRETTOKEN") && !shown.contains("tempauth"),
        "{shown}"
    );
    assert!(!shown.contains("dl/f.bin"), "{shown}");

    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let file = fake.add_file(&drive, &root, "a.txt", b"hello").unwrap();
    let g = graph(&fake);
    let (_, url) = g.item(&drive, &file).await.unwrap();
    let url = url.unwrap();
    let response = g.open_download(&url).await.unwrap();
    let shown = format!("{response:?}");
    assert!(
        !shown.contains("127.0.0.1") && !shown.contains("download/"),
        "{shown}"
    );
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello");
}

// ---- writes, upload sessions, versions and library settings ------------------------------------

/// A library the app may write to.
fn writable_library(fake: &FakeGraph) -> (String, String) {
    assert!(fake.set_grant_role("team", "write"));
    library(fake)
}

/// A file holding `bytes`, and the upload body that describes it.
fn upload(bytes: &[u8]) -> (tempfile::NamedTempFile, UploadBody) {
    use std::io::Write as _;
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    file.flush().unwrap();
    let mut quick = QuickXor::new();
    quick.update(bytes);
    let body = UploadBody {
        path: file.path().to_path_buf(),
        size: u64::try_from(bytes.len()).unwrap(),
        quick_xor: quick.finalize_base64(),
    };
    (file, body)
}

/// `len` bytes that differ from place to place, so a piece sent out of order shows.
fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i * 7 + i / 251) % 251).unwrap())
        .collect()
}

/// The requests the fake answered after the first `from` of its log, as `(method, path)`.
fn requests_since(fake: &FakeGraph, from: usize) -> Vec<(String, String)> {
    fake.log()
        .into_iter()
        .skip(from)
        .map(|e| (e.method, e.path))
        .collect()
}

#[tokio::test]
async fn new_file_put_and_name_taken() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = writable_library(&fake);
    let g = graph(&fake);
    let (_keep, body) = upload(b"first draft");
    let target = Target::New {
        parent: &root,
        name: "new file.txt",
    };
    let written = g.put_content(&drive, target, &body, None).await.unwrap();
    assert_eq!(written.item.name, "new file.txt");
    assert_eq!(written.item.size, 11);
    assert_eq!(written.item.kind, GraphKind::File);
    assert_eq!(written.strict, None);
    assert_eq!(
        fake.content(&drive, &written.item.id).unwrap(),
        b"first draft"
    );
    assert_eq!(
        fake.child(&drive, &root, "new file.txt"),
        Some(written.item.id)
    );

    // The name is taken, whatever its case: the second one is not a replacement.
    let (_keep2, other) = upload(b"second");
    for name in ["new file.txt", "NEW FILE.txt"] {
        let target = Target::New {
            parent: &root,
            name,
        };
        let err = g
            .put_content(&drive, target, &other, None)
            .await
            .unwrap_err();
        assert_eq!(err, GraphError::NameTaken, "{name}");
    }
    assert_eq!(fake.writes(), 1);

    // A name SharePoint forbids.
    let target = Target::New {
        parent: &root,
        name: "ends with a dot.",
    };
    let err = g
        .put_content(&drive, target, &other, None)
        .await
        .unwrap_err();
    assert_eq!(err, GraphError::BadName);
}

#[tokio::test]
async fn replace_with_stale_if_match_is_conflict() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = writable_library(&fake);
    let file = fake.add_file(&drive, &root, "a.txt", b"one").unwrap();
    let g = graph(&fake);
    let (before, _) = g.item(&drive, &file).await.unwrap();
    let tag = before.etag.clone().unwrap();

    let (_k1, body) = upload(b"two!");
    let written = g
        .put_content(&drive, Target::Item(&file), &body, Some(&tag))
        .await
        .unwrap();
    assert_eq!(written.item.id, file);
    assert_eq!(written.item.size, 4);
    assert_eq!(fake.content(&drive, &file).unwrap(), b"two!");

    // The tag is stale now: SharePoint changed the file since it was read.
    let (_k2, again) = upload(b"three");
    let err = g
        .put_content(&drive, Target::Item(&file), &again, Some(&tag))
        .await
        .unwrap_err();
    assert_eq!(err, GraphError::Conflict);
    assert_eq!(
        fake.content(&drive, &file).unwrap(),
        b"two!",
        "nothing was written"
    );

    // With no tag the file is replaced whatever it is.
    g.put_content(&drive, Target::Item(&file), &again, None)
        .await
        .unwrap();
    assert_eq!(fake.content(&drive, &file).unwrap(), b"three");

    // Checked out by somebody: locked.
    fake.set_checked_out_by(&drive, &file, Some("Someone Else"));
    let err = g
        .put_content(&drive, Target::Item(&file), &body, None)
        .await
        .unwrap_err();
    assert_eq!(err, GraphError::Locked);
}

#[tokio::test]
async fn upload_sizes_around_the_limits() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = writable_library(&fake);
    let g = graph(&fake);
    let simple = usize::try_from(SIMPLE_UPLOAD_MAX).unwrap();
    let piece = usize::try_from(UPLOAD_PIECE).unwrap();
    assert_eq!(piece % 327_680, 0, "pieces are multiples of 320 KiB");
    // (size, simple PUTs, sessions, pieces)
    let cases = [
        (0, 1, 0, 0),
        (simple, 1, 0, 0),
        (simple + 1, 0, 1, 1),
        (piece + 1, 0, 1, 2),
    ];
    for (size, simples, sessions, pieces) in cases {
        let bytes = pattern(size);
        let (_keep, body) = upload(&bytes);
        let name = format!("size-{size}.bin");
        let from = fake.log().len();
        let written = g
            .put_content(
                &drive,
                Target::New {
                    parent: &root,
                    name: &name,
                },
                &body,
                None,
            )
            .await
            .unwrap();
        assert_eq!(written.item.size, u64::try_from(size).unwrap(), "{size}");
        assert!(
            fake.content(&drive, &written.item.id).unwrap() == bytes,
            "the bytes read back are the bytes sent ({size})"
        );
        let seen = requests_since(&fake, from);
        let count = |method: &str, ends: &str, has: &str| {
            seen.iter()
                .filter(|(m, p)| m == method && p.ends_with(ends) && p.contains(has))
                .count()
        };
        assert_eq!(
            count("PUT", "/content", "/v1.0/"),
            simples,
            "simple PUTs of {size}"
        );
        assert_eq!(
            count("POST", "/createUploadSession", "/v1.0/"),
            sessions,
            "sessions of {size}"
        );
        assert_eq!(count("PUT", "", "/upload/"), pieces, "pieces of {size}");

        // The same size, replacing a file.
        let again = pattern(size + 1);
        let (_keep2, body2) = upload(&again);
        g.put_content(&drive, Target::Item(&written.item.id), &body2, None)
            .await
            .unwrap();
        assert!(fake.content(&drive, &written.item.id).unwrap() == again);
    }
    assert_eq!(fake.seen().download_token_faults, 0);
}

#[tokio::test]
async fn a_rewritten_or_hashless_answer_is_reported_not_failed() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = writable_library(&fake);
    let g = graph(&fake);
    let (_keep, body) = upload(b"what was sent");
    let new = |name| Target::New {
        parent: &root,
        name,
    };

    // As sent: the hash matches.
    let same = g
        .put_content(&drive, new("same.txt"), &body, None)
        .await
        .unwrap();
    assert_eq!(same.sent_hash_matched, Some(true));

    // SharePoint rewrote the file: the write stands, and the caller gets the new item.
    fake.rewrite_next_upload();
    let written = g
        .put_content(&drive, new("report.docx"), &body, None)
        .await
        .unwrap();
    assert_eq!(written.sent_hash_matched, Some(false));
    assert_eq!(written.item.name, "report.docx");
    assert!(written.item.etag.is_some());
    assert_eq!(
        fake.child(&drive, &root, "report.docx"),
        Some(written.item.id.clone())
    );

    // A replace too: the item carries the id and the tag to base the next write on.
    fake.rewrite_next_upload();
    let again = g
        .put_content(&drive, Target::Item(&written.item.id), &body, None)
        .await
        .unwrap();
    assert_eq!(again.sent_hash_matched, Some(false));
    assert_eq!(again.item.id, written.item.id);
    assert_ne!(again.item.etag, written.item.etag);
}

#[tokio::test]
async fn upload_session_sends_no_token_and_address_never_logged() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = writable_library(&fake);
    let g = graph(&fake);
    let bytes = pattern(usize::try_from(UPLOAD_PIECE).unwrap() + 5);
    let (_keep, body) = upload(&bytes);
    g.put_content(
        &drive,
        Target::New {
            parent: &root,
            name: "big.bin",
        },
        &body,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        fake.seen().download_token_faults,
        0,
        "pieces carry no token"
    );

    // A refusal at the end of a session says nothing of the address.
    fake.set_max_file_size(1000);
    let err = g
        .put_content(
            &drive,
            Target::New {
                parent: &root,
                name: "bigger.bin",
            },
            &body,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err, GraphError::TooLarge);
    let shown = format!("{err} {err:?} {g:?}");
    assert!(
        !shown.contains("/upload") && !shown.contains("tempauth"),
        "{shown}"
    );
    assert_eq!(fake.seen().download_token_faults, 0);

    // A simple PUT over the file-size limit is TooLarge as well.
    let (_k, small) = upload(&pattern(2000));
    let err = g
        .put_content(
            &drive,
            Target::New {
                parent: &root,
                name: "small.bin",
            },
            &small,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err, GraphError::TooLarge);
}

#[tokio::test]
async fn folder_patch_delete_round_trip() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = writable_library(&fake);
    let g = graph(&fake);

    let docs = g.create_folder(&drive, &root, "Docs").await.unwrap();
    assert_eq!(docs.kind, GraphKind::Folder);
    assert_eq!(docs.name, "Docs");
    assert_eq!(
        g.create_folder(&drive, &root, "docs").await.unwrap_err(),
        GraphError::NameTaken
    );
    assert_eq!(
        g.create_folder(&drive, &root, "bad.").await.unwrap_err(),
        GraphError::BadName
    );
    let other = g.create_folder(&drive, &root, "Other").await.unwrap();

    // Rename, then move, then both.
    let renamed = g
        .update_item(&drive, &docs.id, Some("Papers"), None, None)
        .await
        .unwrap();
    assert_eq!(renamed.name, "Papers");
    let moved = g
        .update_item(&drive, &docs.id, None, Some(&other.id), None)
        .await
        .unwrap();
    assert_eq!(moved.parent_id.as_deref(), Some(other.id.as_str()));
    let found = g.child(&drive, &other.id, "Papers").await.unwrap();
    assert_eq!(found.id, docs.id);
    assert_eq!(
        g.child(&drive, &root, "Papers").await.unwrap_err(),
        GraphError::NotFound
    );
    let both = g
        .update_item(&drive, &docs.id, Some("Final"), Some(&root), None)
        .await
        .unwrap();
    assert_eq!(
        (both.name.as_str(), both.parent_id.as_deref()),
        ("Final", Some(root.as_str()))
    );
    // A name that is taken, and one that is forbidden.
    assert_eq!(
        g.update_item(&drive, &docs.id, Some("other"), None, None)
            .await
            .unwrap_err(),
        GraphError::NameTaken
    );
    assert_eq!(
        g.update_item(&drive, &docs.id, Some("bad."), None, None)
            .await
            .unwrap_err(),
        GraphError::BadName
    );
    assert!(matches!(
        g.update_item(&drive, &docs.id, None, None, None).await,
        Err(GraphError::Failed(_))
    ));

    // A case-only rename is one patch, not a clash with itself.
    let file = fake.add_file(&drive, &root, "report.docx", b"r").unwrap();
    let from = fake.log().len();
    let cased = g
        .update_item(&drive, &file, Some("Report.docx"), None, None)
        .await
        .unwrap();
    assert_eq!(cased.name, "Report.docx");
    assert_eq!(
        requests_since(&fake, from)
            .iter()
            .filter(|(m, _)| m == "PATCH")
            .count(),
        1
    );

    // Delete goes to the recycle bin; deleting what is gone is fine.
    g.delete_item(&drive, &docs.id, false).await.unwrap();
    assert_eq!(fake.recycle_bin(&drive), vec![docs.id.clone()]);
    g.delete_item(&drive, &docs.id, false).await.unwrap();
    assert_eq!(
        g.child(&drive, &root, "Final").await.unwrap_err(),
        GraphError::NotFound
    );
    g.delete_item(&drive, "no-such-item", true).await.unwrap();
}

#[tokio::test]
async fn permanent_delete_refused_falls_to_error() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = writable_library(&fake);
    let file = fake.add_file(&drive, &root, "keep.txt", b"keep").unwrap();
    let g = graph(&fake);
    fake.set_permanent_delete(false);
    assert_eq!(
        g.delete_item(&drive, &file, true).await.unwrap_err(),
        GraphError::Forbidden
    );
    assert_eq!(fake.content(&drive, &file).unwrap(), b"keep");
    assert!(fake.recycle_bin(&drive).is_empty());

    fake.set_permanent_delete(true);
    g.delete_item(&drive, &file, true).await.unwrap();
    assert!(fake.content(&drive, &file).is_none());
    assert!(fake.recycle_bin(&drive).is_empty(), "not in the bin");
}

#[tokio::test]
async fn versions_listed_and_old_version_opens() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = writable_library(&fake);
    let file = fake.add_file(&drive, &root, "a.txt", b"one").unwrap();
    let g = graph(&fake);
    for text in [&b"second"[..], b"third one"] {
        let (_keep, body) = upload(text);
        g.put_content(&drive, Target::Item(&file), &body, None)
            .await
            .unwrap();
    }
    let listed = g.versions(&drive, &file).await.unwrap();
    let expected = fake.versions(&drive, &file);
    assert!(expected.len() >= 3);
    let seen: Vec<(String, u64)> = listed.iter().map(|v| (v.id.clone(), v.size)).collect();
    assert_eq!(seen, expected, "newest first, as SharePoint gives them");
    assert!(listed.iter().all(|v| v.modified_ns.is_some()));
    assert!(
        listed
            .iter()
            .all(|v| v.modified_by.as_deref() == Some("Fake Editor"))
    );

    let oldest = listed.last().unwrap();
    assert_eq!(oldest.size, 3);
    let opened = g.open_version(&drive, &file, &oldest.id).await.unwrap();
    assert_eq!(opened.bytes().await.unwrap(), b"one");
    assert_eq!(fake.seen().download_token_faults, 0);
    assert_eq!(
        g.open_version(&drive, &file, "9999.0").await.unwrap_err(),
        GraphError::NotFound
    );
}

#[tokio::test]
async fn strict_settings_are_recognised() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    assert!(fake.set_grant_role("team", "write"));
    let g = graph(&fake);
    let cases = [
        ("Plain", FakeSettings::default(), None, Some(0)),
        (
            "Checkout",
            FakeSettings {
                check_out: true,
                ..FakeSettings::default()
            },
            Some(StrictSetting::CheckOut),
            Some(0),
        ),
        (
            "Columns",
            FakeSettings {
                required_column: true,
                ..FakeSettings::default()
            },
            Some(StrictSetting::RequiredColumns),
            Some(0),
        ),
        (
            "Minor",
            FakeSettings {
                minor_versions: true,
                ..FakeSettings::default()
            },
            Some(StrictSetting::MinorVersions),
            Some(0),
        ),
        (
            "Approval",
            FakeSettings {
                approval: true,
                ..FakeSettings::default()
            },
            Some(StrictSetting::Approval),
            Some(2),
        ),
    ];
    for (name, settings, strict, moderation) in cases {
        let drive = fake.add_drive("team", name).unwrap();
        let root = fake.root_id(&drive).unwrap();
        assert!(fake.set_library_settings(&drive, settings));
        let (_keep, body) = upload(b"settings");
        let written = g
            .put_content(
                &drive,
                Target::New {
                    parent: &root,
                    name: "s.txt",
                },
                &body,
                None,
            )
            .await
            .unwrap();
        assert_eq!(written.strict, strict, "{name}");
        assert_eq!(
            g.moderation_of(&drive, &written.item.id).await.unwrap(),
            moderation,
            "{name}"
        );

        let read = g.library_settings(&drive).await.unwrap();
        assert_eq!(
            read.required_columns,
            if settings.required_column {
                vec!["Department".to_owned()]
            } else {
                Vec::new()
            },
            "{name}"
        );
        // The list answer does not say these; they stay unknown.
        assert_eq!(
            (read.check_out, read.approval, read.minor_versions),
            (None, None, None),
            "{name}"
        );
    }
}

#[tokio::test]
async fn writes_while_away_are_paced_errors() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = writable_library(&fake);
    let g = graph(&fake);
    let (_keep, body) = upload(b"away");
    g.drive(&drive).await.unwrap(); // a token is held already
    fake.set_away(Some(AwayMode::Throttled(120)));
    let err = g
        .put_content(
            &drive,
            Target::New {
                parent: &root,
                name: "a.txt",
            },
            &body,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, GraphError::Throttled { .. }), "{err:?}");
    // The hold-off gate covers the other write calls: no request goes out.
    let before = fake.log().len();
    let err = g.create_folder(&drive, &root, "F").await.unwrap_err();
    assert!(matches!(err, GraphError::Throttled { .. }), "{err:?}");
    assert_eq!(fake.log().len(), before);
    fake.set_away(None);
}
