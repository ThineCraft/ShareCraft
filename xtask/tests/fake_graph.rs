//! The fake Graph: its token endpoint, delta feed, item answers, downloads, throttling and
//! request log, driven over real sockets on 127.0.0.1.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;
use fake_graph::quickxor;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use fake_graph::{Config, DownloadFault, FakeGraph, ItemFault, Spell};
use serde_json::Value;

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

fn call(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Reply {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut head = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .expect("a status");
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Reply {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn token_form(config: &Config) -> String {
    format!(
        "grant_type=client_credentials&client_id={}&client_secret={}&scope=https%3A%2F%2Fgraph.microsoft.com%2F.default",
        config.client_id, config.secret
    )
}

fn get_token(fake: &FakeGraph) -> String {
    let config = fake.config();
    let reply = call(
        fake.graph_addr(),
        "POST",
        &format!("/{}/oauth2/v2.0/token", config.tenant_id),
        &[("Content-Type", "application/x-www-form-urlencoded")],
        token_form(&config).as_bytes(),
    );
    assert_eq!(reply.status, 200);
    reply.json()["access_token"].as_str().unwrap().to_owned()
}

fn get(fake: &FakeGraph, token: &str, target: &str) -> Reply {
    call(
        fake.graph_addr(),
        "GET",
        target,
        &[("Authorization", &format!("Bearer {token}"))],
        b"",
    )
}

/// A link the fake gave, as the path and query a client would request.
fn local(fake: &FakeGraph, link: &str) -> String {
    link.strip_prefix(&fake.graph_base()).unwrap().to_owned()
}

/// Follows a delta from `target` to its end: every item (with repeats) and the delta link.
fn run_delta(fake: &FakeGraph, token: &str, target: &str) -> (Vec<Value>, String, usize) {
    let mut items = Vec::new();
    let mut next = target.to_owned();
    let mut pages = 0;
    loop {
        let reply = get(fake, token, &next);
        assert_eq!(reply.status, 200, "{next}");
        let page = reply.json();
        pages += 1;
        items.extend(page["value"].as_array().unwrap().iter().cloned());
        if let Some(link) = page["@odata.nextLink"].as_str() {
            next = local(fake, link);
        } else {
            let done = page["@odata.deltaLink"].as_str().expect("a delta link");
            return (items, local(fake, done), pages);
        }
    }
}

fn library(fake: &FakeGraph) -> (String, String) {
    let drive = fake.add_drive("team", "Documents").unwrap();
    let root = fake.root_id(&drive).unwrap();
    (drive, root)
}

#[test]
fn token_needs_right_secret() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let config = fake.config();
    let path = format!("/{}/oauth2/v2.0/token", config.tenant_id);
    let form = [("Content-Type", "application/x-www-form-urlencoded")];

    let wrong = token_form(&config).replace(&config.secret, "not-the-secret");
    let reply = call(fake.graph_addr(), "POST", &path, &form, wrong.as_bytes());
    assert_eq!(reply.status, 401);
    assert_eq!(reply.json()["error"], "invalid_client");

    let other_tenant = format!(
        "/{}/oauth2/v2.0/token",
        "00000000-0000-4000-8000-000000000000"
    );
    let reply = call(
        fake.graph_addr(),
        "POST",
        &other_tenant,
        &form,
        token_form(&config).as_bytes(),
    );
    assert_eq!(reply.status, 400);

    let reply = call(
        fake.graph_addr(),
        "POST",
        &path,
        &form,
        token_form(&config).as_bytes(),
    );
    assert_eq!(reply.status, 200);
    let body = reply.json();
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["expires_in"], 3600);
    let token = body["access_token"].as_str().unwrap();
    assert_eq!(
        get(
            &fake,
            token,
            "/v1.0/sites/fake.sharepoint.com:/sites/team:/drives"
        )
        .status,
        200
    );
    assert_eq!(
        get(
            &fake,
            "made-up",
            "/v1.0/sites/fake.sharepoint.com:/sites/team:/drives"
        )
        .status,
        401
    );
    let none = call(fake.graph_addr(), "GET", "/v1.0/drives/x", &[], b"");
    assert_eq!(none.status, 401);
}

#[test]
fn expired_tokens_are_refused() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let token = get_token(&fake);
    let target = "/v1.0/sites/fake.sharepoint.com:/sites/team:/drives";
    assert_eq!(get(&fake, &token, target).status, 200);
    fake.expire_tokens();
    assert_eq!(get(&fake, &token, target).status, 401);
    let fresh = get_token(&fake);
    assert_eq!(get(&fake, &fresh, target).status, 200);
}

#[test]
fn site_host_names_the_tenant() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let reply = call(fake.graph_addr(), "GET", "/_vti_bin/client.svc", &[], b"");
    assert_eq!(reply.status, 401);
    assert_eq!(
        reply.header("www-authenticate"),
        Some(format!("Bearer realm=\"{}\"", fake.config().tenant_id).as_str())
    );
}

#[test]
fn delta_pages_then_link() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let mut ids = vec![root.clone()];
    for n in 0..5 {
        ids.push(
            fake.add_file(
                &drive,
                &root,
                &format!("f{n}.txt"),
                format!("content {n}").as_bytes(),
            )
            .unwrap(),
        );
    }
    fake.set_page_size(2);
    let token = get_token(&fake);
    let (items, link, pages) =
        run_delta(&fake, &token, &format!("/v1.0/drives/{drive}/root/delta"));
    assert_eq!(pages, 3);
    let mut seen: Vec<&str> = items.iter().map(|i| i["id"].as_str().unwrap()).collect();
    seen.sort_unstable();
    let mut want: Vec<&str> = ids.iter().map(String::as_str).collect();
    want.sort_unstable();
    assert_eq!(seen, want);
    assert!(items.iter().any(|i| i["root"].is_object()));

    // Nothing changed: an empty page and a delta link again.
    let (items, link2, pages) = run_delta(&fake, &token, &link);
    assert!(items.is_empty());
    assert_eq!(pages, 1);

    // One change: only that item.
    let added = fake.add_file(&drive, &root, "late.txt", b"late").unwrap();
    let (items, _, _) = run_delta(&fake, &token, &link2);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], added.as_str());
    assert_eq!(items[0]["name"], "late.txt");
}

#[test]
fn renamed_folder_reports_only_the_folder() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let folder = fake.add_folder(&drive, &root, "Plans").unwrap();
    fake.add_file(&drive, &folder, "a.txt", b"a").unwrap();
    fake.add_file(&drive, &folder, "b.txt", b"b").unwrap();
    let token = get_token(&fake);
    let (_, link, _) = run_delta(&fake, &token, &format!("/v1.0/drives/{drive}/root/delta"));

    assert!(fake.rename(&drive, &folder, "Plans 2027"));
    let (items, link, _) = run_delta(&fake, &token, &link);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], folder.as_str());
    assert_eq!(items[0]["name"], "Plans 2027");
    assert!(items[0]["folder"].is_object());

    // Moving an item reports the item with its new parent; deleting reports the deleted facet.
    let other = fake.add_folder(&drive, &root, "Other").unwrap();
    let file = fake.add_file(&drive, &folder, "c.txt", b"c").unwrap();
    let (_, link, _) = run_delta(&fake, &token, &link);
    assert!(fake.move_to(&drive, &file, &other));
    let (items, link, _) = run_delta(&fake, &token, &link);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["parentReference"]["id"], other.as_str());
    assert!(fake.delete(&drive, &file));
    let (items, _, _) = run_delta(&fake, &token, &link);
    assert_eq!(items.len(), 1);
    assert!(items[0]["deleted"].is_object());
}

#[test]
fn forced_resync_is_410() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    fake.add_file(&drive, &root, "a.txt", b"a").unwrap();
    let token = get_token(&fake);
    let (_, link, _) = run_delta(&fake, &token, &format!("/v1.0/drives/{drive}/root/delta"));

    fake.force_resync(&drive);
    let reply = get(&fake, &token, &link);
    assert_eq!(reply.status, 410);
    assert_eq!(
        reply.json()["error"]["code"],
        "resyncChangesApplyDifferences"
    );
    let again = reply.header("location").expect("a Location").to_owned();
    // The way out is a delta from the start, which works, and so does its link.
    let (items, link, _) = run_delta(&fake, &token, &local(&fake, &again));
    assert_eq!(items.len(), 2);
    assert_eq!(get(&fake, &token, &link).status, 200);
}

#[test]
fn delta_facets_follow_the_request() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let restricted = fake.add_folder(&drive, &root, "HR").unwrap();
    fake.set_own_permissions(&drive, &restricted, true);
    let book = fake.add_package(&drive, &root, "Notes").unwrap();
    let bad = fake.add_file(&drive, &root, "bad.pdf", b"x").unwrap();
    fake.set_malware(&drive, &bad, true);
    let token = get_token(&fake);
    let target = format!("/v1.0/drives/{drive}/root/delta");

    let plain = get(&fake, &token, &target).json();
    let find = |page: &Value, id: &str| {
        page["value"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id)
            .cloned()
            .unwrap()
    };
    assert!(find(&plain, &restricted).get("shared").is_none());
    assert!(find(&plain, &book)["package"].is_object());
    assert!(find(&plain, &bad)["malware"].is_object());

    let asked = call(
        fake.graph_addr(),
        "GET",
        &target,
        &[
            ("Authorization", &format!("Bearer {token}")),
            ("Prefer", "deltashowremovedasdeleted, hierarchicalsharing"),
        ],
        b"",
    )
    .json();
    assert!(find(&asked, &restricted)["shared"].is_object());
    assert!(find(&asked, &bad).get("shared").is_none());
}

#[test]
fn a_permission_change_alone_is_reported_only_when_asked_for() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let folder = fake.add_folder(&drive, &root, "Payroll").unwrap();
    let token = get_token(&fake);
    let (_, link, _) = run_delta(&fake, &token, &format!("/v1.0/drives/{drive}/root/delta"));

    fake.set_own_permissions(&drive, &folder, true);
    let with = |prefer: &str| {
        call(
            fake.graph_addr(),
            "GET",
            &link,
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("Prefer", prefer),
            ],
            b"",
        )
        .json()
    };
    // Without the preference, nothing: the content tags did not change.
    let plain = with("deltashowremovedasdeleted, hierarchicalsharing");
    assert!(plain["value"].as_array().unwrap().is_empty());
    // With it, the folder, its facet and the annotation.
    let asked = with("deltashowremovedasdeleted, hierarchicalsharing, deltashowsharingchanges");
    let items = asked["value"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], folder.as_str());
    assert!(items[0]["shared"].is_object());
    assert_eq!(items[0]["@microsoft.graph.sharedChanged"], "True");
    assert!(
        items[0]["webUrl"]
            .as_str()
            .unwrap()
            .ends_with("/Documents/Payroll")
    );
}

#[test]
fn repeated_items_come_twice() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let file = fake.add_file(&drive, &root, "a.txt", b"a").unwrap();
    fake.set_repeat_items(true);
    let token = get_token(&fake);
    let (items, _, _) = run_delta(&fake, &token, &format!("/v1.0/drives/{drive}/root/delta"));
    assert!(items.len() >= 3);
    let count = |id: &str| items.iter().filter(|i| i["id"] == id).count();
    assert!(count(&root) == 2 || count(&file) == 2);
}

#[test]
fn throttle_sends_retry_after() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let token = get_token(&fake);
    let target = "/v1.0/sites/fake.sharepoint.com:/sites/team:/drives";
    fake.throttle(429, 7, Spell::Next(2));
    for _ in 0..2 {
        let reply = get(&fake, &token, target);
        assert_eq!(reply.status, 429);
        assert_eq!(reply.header("retry-after"), Some("7"));
    }
    assert_eq!(get(&fake, &token, target).status, 200);

    fake.throttle(503, 3, Spell::For(Duration::from_secs(30)));
    let reply = get(&fake, &token, target);
    assert_eq!(reply.status, 503);
    assert_eq!(reply.header("retry-after"), Some("3"));
    fake.clear_throttle();
    assert_eq!(get(&fake, &token, target).status, 200);
}

#[test]
fn download_needs_no_token() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let content = b"the quick brown fox".to_vec();
    let file = fake.add_file(&drive, &root, "fox.txt", &content).unwrap();
    let token = get_token(&fake);

    let item = get(&fake, &token, &format!("/v1.0/drives/{drive}/items/{file}")).json();
    assert_eq!(item["name"], "fox.txt");
    assert_eq!(item["size"], content.len());
    assert_eq!(
        item["file"]["hashes"]["quickXorHash"],
        quickxor::hash_bytes(&content).as_str()
    );
    let url = item["@microsoft.graph.downloadUrl"].as_str().unwrap();
    let base = format!("http://{}", fake.download_addr());
    let path = url.strip_prefix(&base).expect("the second port");
    assert!(path.starts_with("/download/"));
    assert_ne!(fake.download_addr().port(), fake.graph_addr().port());

    let reply = call(fake.download_addr(), "GET", path, &[], b"");
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, content);
    assert_eq!(fake.seen().download_token_faults, 0);

    // A token sent to the download host is a fault, and is counted.
    let reply = call(
        fake.download_addr(),
        "GET",
        path,
        &[("Authorization", &format!("Bearer {token}"))],
        b"",
    );
    assert_eq!(reply.status, 200);
    assert_eq!(fake.seen().download_token_faults, 1);
}

#[test]
fn item_faults_come_on_command() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let file = fake.add_file(&drive, &root, "a.txt", b"a").unwrap();
    let token = get_token(&fake);
    let target = format!("/v1.0/drives/{drive}/items/{file}");
    for (fault, status) in [
        (ItemFault::NotFound, 404),
        (ItemFault::Forbidden, 403),
        (ItemFault::Locked, 423),
    ] {
        fake.fail_item(&drive, &file, Some(fault));
        assert_eq!(get(&fake, &token, &target).status, status);
    }
    fake.fail_item(&drive, &file, None);
    assert_eq!(get(&fake, &token, &target).status, 200);
    fake.delete(&drive, &file);
    assert_eq!(get(&fake, &token, &target).status, 404);
}

#[test]
fn download_can_be_cut_or_wrong() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let content = vec![b'z'; 1000];
    let file = fake.add_file(&drive, &root, "z.bin", &content).unwrap();
    let token = get_token(&fake);
    let item_path = format!("/v1.0/drives/{drive}/items/{file}");
    let path_of = || {
        let item = get(&fake, &token, &item_path).json();
        let url = item["@microsoft.graph.downloadUrl"]
            .as_str()
            .unwrap()
            .to_owned();
        url.strip_prefix(&format!("http://{}", fake.download_addr()))
            .unwrap()
            .to_owned()
    };

    fake.download_fault(&drive, &file, Some(DownloadFault::CutAfter(100)));
    let reply = call(fake.download_addr(), "GET", &path_of(), &[], b"");
    assert_eq!(reply.header("content-length"), Some("1000"));
    assert_eq!(reply.body.len(), 100);

    fake.download_fault(&drive, &file, Some(DownloadFault::WrongBytes));
    let reply = call(fake.download_addr(), "GET", &path_of(), &[], b"");
    assert_eq!(reply.body.len(), 1000);
    assert_ne!(reply.body, content);
    assert_ne!(
        quickxor::hash_bytes(&reply.body),
        quickxor::hash_bytes(&content)
    );
}

#[test]
fn a_revoked_site_is_403() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let token = get_token(&fake);
    let listing = "/v1.0/sites/fake.sharepoint.com:/sites/team:/drives";
    let list = get(&fake, &token, listing).json();
    assert_eq!(list["value"][0]["id"], drive.as_str());
    assert_eq!(list["value"][0]["driveType"], "documentLibrary");
    let web_url = list["value"][0]["webUrl"].as_str().unwrap().to_owned();

    fake.revoke("team");
    for target in [
        listing.to_owned(),
        format!("/v1.0/drives/{drive}"),
        format!("/v1.0/drives/{drive}/root/delta"),
        format!("/v1.0/drives/{drive}/items/{root}"),
    ] {
        assert_eq!(get(&fake, &token, &target).status, 403, "{target}");
    }
    fake.grant("team");
    assert_eq!(get(&fake, &token, listing).status, 200);

    // The address of a library finds its drive through /shares.
    use base64::Engine as _;
    let share = format!(
        "u!{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&web_url)
    );
    let item = get(&fake, &token, &format!("/v1.0/shares/{share}/driveItem")).json();
    assert_eq!(item["parentReference"]["driveId"], drive.as_str());
}

#[test]
fn log_has_no_query_strings() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    fake.add_file(&drive, &root, "a.txt", b"a").unwrap();
    let token = get_token(&fake);
    let (_, link, _) = run_delta(
        &fake,
        &token,
        &format!("/v1.0/drives/{drive}/root/delta?token=t1&$select=id"),
    );
    get(&fake, &token, &link);
    get(
        &fake,
        &token,
        &format!("/v1.0/drives/{drive}?$select=id,name&secret=hunter2"),
    );
    let log = fake.log();
    assert!(log.len() >= 4);
    for entry in &log {
        assert!(!entry.path.contains('?'), "{}", entry.path);
        assert!(!entry.path.contains("hunter2"));
        assert!(!entry.path.contains(&token));
        assert!(!entry.method.is_empty());
        assert_ne!(entry.status, 0);
    }
    assert_eq!(log[0].method, "POST");
    assert!(log[0].path.ends_with("/oauth2/v2.0/token"));
    assert_eq!(log[0].status, 200);
    // The delta paths are there, without what followed the question mark.
    assert!(
        log.iter()
            .any(|e| e.path == format!("/v1.0/drives/{drive}/root/delta") && e.status == 200)
    );
}

#[test]
fn drive_gives_sharepoint_ids_when_selected_and_its_root() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let token = get_token(&fake);

    let plain = get(&fake, &token, &format!("/v1.0/drives/{drive}")).json();
    assert!(plain.get("sharePointIds").is_none(), "only when selected");

    let selected = get(
        &fake,
        &token,
        &format!("/v1.0/drives/{drive}?$select=id,name,webUrl,driveType,sharePointIds"),
    )
    .json();
    let ids = &selected["sharePointIds"];
    assert_eq!(ids["siteUrl"], "https://fake.sharepoint.com/sites/team");
    // The site's own id, as the site address answers it, is host,siteId,webId.
    let site = get(
        &fake,
        &token,
        "/v1.0/sites/fake.sharepoint.com:/sites/team:",
    )
    .json();
    let key = format!(
        "fake.sharepoint.com,{},{}",
        ids["siteId"].as_str().unwrap(),
        ids["webId"].as_str().unwrap()
    );
    assert_eq!(site["id"], key.as_str());

    let top = get(&fake, &token, &format!("/v1.0/drives/{drive}/root"));
    assert_eq!(top.status, 200);
    let top = top.json();
    assert_eq!(top["id"], root.as_str());
    assert!(top.get("root").is_some());
    assert!(top.get("@microsoft.graph.downloadUrl").is_none());
    assert_eq!(
        get(&fake, &token, "/v1.0/drives/b!nosuchdrive/root").status,
        404
    );
}

#[test]
fn openid_configuration_names_the_tenant_and_the_realm_can_be_hidden() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let tenant = fake.config().tenant_id;
    let reply = call(
        fake.graph_addr(),
        "GET",
        "/fake.onmicrosoft.com/v2.0/.well-known/openid-configuration",
        &[],
        b"",
    );
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.json()["issuer"],
        format!("https://login.microsoftonline.com/{tenant}/v2.0").as_str()
    );
    let other = call(
        fake.graph_addr(),
        "GET",
        "/other.onmicrosoft.com/v2.0/.well-known/openid-configuration",
        &[],
        b"",
    );
    assert_eq!(other.status, 400);

    fake.set_realm(false);
    let reply = call(fake.graph_addr(), "GET", "/_vti_bin/client.svc", &[], b"");
    assert_eq!(reply.status, 401);
    assert_eq!(reply.header("www-authenticate"), None);
}
