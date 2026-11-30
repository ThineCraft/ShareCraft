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

use fake_graph::{
    Admin, AwayMode, Config, DownloadFault, FakeGraph, FakeSettings, ItemFault, Role, Spell,
};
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

/// A request with the app's token (and `headers` besides).
fn send(
    fake: &FakeGraph,
    method: &str,
    target: &str,
    token: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Reply {
    let auth = format!("Bearer {token}");
    let mut all = vec![("Authorization", auth.as_str())];
    all.extend_from_slice(headers);
    call(fake.graph_addr(), method, target, &all, body)
}

const JSON: (&str, &str) = ("Content-Type", "application/json");

/// What comes back when the fake closes the connection without answering: nothing.
fn heard_nothing(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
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
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    raw
}

/// Sets the role of the app's grant on `team` the way an administrator does: signs in with a
/// device code and changes the permission through the directory.
fn grant_role(fake: &FakeGraph, role: &str) {
    let form = [("Content-Type", "application/x-www-form-urlencoded")];
    let code = call(
        fake.graph_addr(),
        "POST",
        "/organizations/oauth2/v2.0/devicecode",
        &form,
        b"client_id=setup-client&scope=openid%20Sites.FullControl.All",
    )
    .json();
    let user = code["user_code"].as_str().unwrap();
    let admin = Admin {
        tid: fake.config().tenant_id,
        name: "admin@fake.onmicrosoft.com".to_owned(),
        roles: vec![Role::GlobalAdmin],
        sites: vec!["team".to_owned()],
    };
    assert!(fake.approve_device(user, admin));
    let body = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&client_id=setup-client&device_code={}",
        code["device_code"].as_str().unwrap()
    );
    let signed_in = call(
        fake.graph_addr(),
        "POST",
        "/organizations/oauth2/v2.0/token",
        &form,
        body.as_bytes(),
    );
    assert_eq!(signed_in.status, 200);
    let admin_token = signed_in.json()["access_token"]
        .as_str()
        .unwrap()
        .to_owned();

    let app_token = get_token(fake);
    let site = get(
        fake,
        &app_token,
        "/v1.0/sites/fake.sharepoint.com:/sites/team:",
    )
    .json();
    let site = site["id"].as_str().unwrap().to_owned();
    let listed = send(
        fake,
        "GET",
        &format!("/v1.0/sites/{site}/permissions"),
        &admin_token,
        &[],
        b"",
    )
    .json();
    let client = fake.config().client_id;
    let perm = listed["value"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["grantedToIdentitiesV2"][0]["application"]["id"] == client.as_str())
        .expect("the app's grant")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let patched = send(
        fake,
        "PATCH",
        &format!("/v1.0/sites/{site}/permissions/{perm}"),
        &admin_token,
        &[JSON],
        format!(r#"{{"roles":["{role}"]}}"#).as_bytes(),
    );
    assert_eq!(patched.status, 200);
    assert_eq!(patched.json()["roles"][0], role);
}

/// An app token, after the grant on `team` was raised to `write`.
fn writer(fake: &FakeGraph) -> String {
    grant_role(fake, "write");
    get_token(fake)
}

/// A new file by name under `parent`, which fails when the name is taken (in any case).
fn put_new(
    fake: &FakeGraph,
    token: &str,
    drive: &str,
    parent: &str,
    name: &str,
    bytes: &[u8],
) -> Reply {
    send(
        fake,
        "PUT",
        &format!(
            "/v1.0/drives/{drive}/items/{parent}:/{name}:/content?@microsoft.graph.conflictBehavior=fail"
        ),
        token,
        &[],
        bytes,
    )
}

fn put_to(fake: &FakeGraph, token: &str, drive: &str, id: &str, bytes: &[u8]) -> Reply {
    send(
        fake,
        "PUT",
        &format!("/v1.0/drives/{drive}/items/{id}/content"),
        token,
        &[],
        bytes,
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

    // An upload address carries a query of its own; the log never holds it.
    grant_role(&fake, "write");
    let opened = send(
        &fake,
        "POST",
        &format!("/v1.0/drives/{drive}/items/{root}:/up.txt:/createUploadSession"),
        &token,
        &[JSON],
        b"{}",
    );
    assert_eq!(opened.status, 200);
    let url = opened.json()["uploadUrl"].as_str().unwrap().to_owned();
    let (path, secret) = url
        .strip_prefix(&fake.download_base())
        .unwrap()
        .split_once('?')
        .unwrap();
    assert!(!secret.is_empty());
    let sent = call(
        fake.download_addr(),
        "PUT",
        &format!("{path}?{secret}"),
        &[("Content-Range", "bytes 0-4/5")],
        b"hello",
    );
    assert_eq!(sent.status, 201);
    let log = fake.log();
    assert!(
        log.iter()
            .any(|e| e.path == path && e.method == "PUT" && e.status == 201)
    );
    for entry in &log {
        assert!(!entry.path.contains('?'), "{}", entry.path);
        assert!(!entry.path.contains(secret), "{}", entry.path);
    }
}

#[test]
fn writes_need_the_write_role() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let existing = fake.add_file(&drive, &root, "a.txt", b"old").unwrap();
    let token = get_token(&fake);

    // The app is granted to read, to begin with.
    assert_eq!(
        fake.site_grants("team"),
        vec![(fake.config().client_id, "read".to_owned())]
    );
    assert_eq!(
        put_new(&fake, &token, &drive, &root, "new.txt", b"x").status,
        403
    );
    assert_eq!(put_to(&fake, &token, &drive, &existing, b"new").status, 403);
    assert_eq!(fake.writes(), 0);
    assert!(fake.child(&drive, &root, "new.txt").is_none());
    assert_eq!(fake.content(&drive, &existing).unwrap(), b"old");

    // The directory raises the grant; the same token now writes.
    grant_role(&fake, "write");
    assert_eq!(fake.site_grants("team")[0].1, "write");
    let made = put_new(&fake, &token, &drive, &root, "new.txt", b"x");
    assert_eq!(made.status, 201);
    assert_eq!(fake.writes(), 1);
    assert_eq!(put_to(&fake, &token, &drive, &existing, b"new").status, 200);

    // Owner and fullcontrol write too; read does not, again.
    for role in ["owner", "fullcontrol"] {
        grant_role(&fake, role);
        assert_eq!(
            put_to(&fake, &token, &drive, &existing, b"again").status,
            200
        );
    }
    grant_role(&fake, "read");
    assert_eq!(
        put_to(&fake, &token, &drive, &existing, b"nope").status,
        403
    );
    assert_eq!(fake.content(&drive, &existing).unwrap(), b"again");
}

#[test]
fn simple_put_replaces_and_adds_a_version() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let id = fake.add_file(&drive, &root, "a.txt", b"one").unwrap();
    let token = writer(&fake);
    let before = get(&fake, &token, &format!("/v1.0/drives/{drive}/items/{id}")).json();
    assert_eq!(fake.versions(&drive, &id), vec![("1.0".to_owned(), 3)]);

    let reply = put_to(&fake, &token, &drive, &id, b"two two");
    assert_eq!(reply.status, 200);
    let item = reply.json();
    assert_eq!(item["id"], id.as_str());
    assert_eq!(item["size"], 7);
    assert_eq!(
        item["file"]["hashes"]["quickXorHash"],
        quickxor::hash_bytes(b"two two").as_str()
    );
    assert_ne!(item["eTag"], before["eTag"]);
    assert_ne!(item["lastModifiedDateTime"], before["lastModifiedDateTime"]);
    assert_eq!(item["publication"]["level"], "published");
    assert_eq!(fake.content(&drive, &id).unwrap(), b"two two");
    assert_eq!(
        fake.versions(&drive, &id),
        vec![("2.0".to_owned(), 7), ("1.0".to_owned(), 3)]
    );

    // The change is in the delta, with the new hash.
    let (items, _, _) = run_delta(&fake, &token, &format!("/v1.0/drives/{drive}/root/delta"));
    let seen = items.iter().find(|i| i["id"] == id.as_str()).unwrap();
    assert_eq!(seen["size"], 7);

    // A folder takes no content; a gone item is 404.
    assert_eq!(put_to(&fake, &token, &drive, &root, b"x").status, 400);
    assert_eq!(put_to(&fake, &token, &drive, "01NOSUCH", b"x").status, 404);
    // Nothing at all is fine.
    assert_eq!(put_to(&fake, &token, &drive, &id, b"").status, 200);
    assert_eq!(fake.content(&drive, &id).unwrap(), b"");
}

#[test]
fn if_match_mismatch_is_412() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let id = fake.add_file(&drive, &root, "a.txt", b"one").unwrap();
    let token = writer(&fake);
    let target = format!("/v1.0/drives/{drive}/items/{id}");
    let etag = get(&fake, &token, &target).json()["eTag"]
        .as_str()
        .unwrap()
        .to_owned();

    let stale = send(
        &fake,
        "PUT",
        &format!("{target}/content"),
        &token,
        &[("If-Match", "\"{OTHER},9\"")],
        b"x",
    );
    assert_eq!(stale.status, 412);
    assert_eq!(fake.content(&drive, &id).unwrap(), b"one");
    assert_eq!(fake.writes(), 0);

    let fresh = send(
        &fake,
        "PUT",
        &format!("{target}/content"),
        &token,
        &[("If-Match", etag.as_str())],
        b"two",
    );
    assert_eq!(fresh.status, 200);
    // The eTag moved on with the write: the old one no longer matches.
    let again = send(
        &fake,
        "PUT",
        &format!("{target}/content"),
        &token,
        &[("If-Match", etag.as_str())],
        b"three",
    );
    assert_eq!(again.status, 412);
    assert_eq!(fake.content(&drive, &id).unwrap(), b"two");
}

#[test]
fn new_file_with_taken_name_is_409() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let taken = fake
        .add_file(&drive, &root, "Report.docx", b"mine")
        .unwrap();
    let token = writer(&fake);

    for name in ["Report.docx", "report.DOCX"] {
        let reply = put_new(&fake, &token, &drive, &root, name, b"other");
        assert_eq!(reply.status, 409, "{name}");
        assert_eq!(reply.json()["error"]["code"], "nameAlreadyExists");
    }
    assert_eq!(fake.content(&drive, &taken).unwrap(), b"mine");
    assert_eq!(fake.writes(), 0);

    // A folder takes the same names.
    let folder = send(
        &fake,
        "POST",
        &format!("/v1.0/drives/{drive}/items/{root}/children"),
        &token,
        &[JSON],
        br#"{"name":"REPORT.docx","folder":{}}"#,
    );
    assert_eq!(folder.status, 409);

    let fresh = put_new(&fake, &token, &drive, &root, "Other.docx", b"new");
    assert_eq!(fresh.status, 201);
    let id = fresh.json()["id"].as_str().unwrap().to_owned();
    // Found by name, in any case.
    assert_eq!(fake.child(&drive, &root, "OTHER.DOCX"), Some(id.clone()));
    assert_eq!(fake.content(&drive, &id).unwrap(), b"new");
    assert_eq!(fresh.json()["parentReference"]["id"], root.as_str());
    assert_eq!(fake.versions(&drive, &id), vec![("1.0".to_owned(), 3)]);

    // A new folder, then a file in it, and a folder with a name that is free.
    let made = send(
        &fake,
        "POST",
        &format!("/v1.0/drives/{drive}/items/{root}/children"),
        &token,
        &[JSON],
        br#"{"name":"Plans","folder":{},"@microsoft.graph.conflictBehavior":"fail"}"#,
    );
    assert_eq!(made.status, 201);
    assert!(made.json()["folder"].is_object());
    let plans = made.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(
        put_new(&fake, &token, &drive, &plans, "a.txt", b"a").status,
        201
    );
    assert_eq!(fake.writes(), 3);
}

#[test]
fn simple_put_over_4_mib_is_refused_but_a_session_takes_it() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let id = fake.add_file(&drive, &root, "a.bin", b"a").unwrap();
    let token = writer(&fake);
    let edge = vec![9u8; 4_194_304];

    // Exactly 4 MiB is a simple upload; one byte more is not.
    assert_eq!(put_to(&fake, &token, &drive, &id, &edge).status, 200);
    assert_eq!(fake.content(&drive, &id).unwrap().len(), 4_194_304);
    let over = put_to(&fake, &token, &drive, &id, &vec![9u8; 4_194_305]);
    assert_eq!(over.status, 413);
    assert_eq!(fake.content(&drive, &id).unwrap().len(), 4_194_304);
    assert_eq!(
        put_new(&fake, &token, &drive, &root, "n1.bin", &edge).status,
        201
    );
    let over = put_new(
        &fake,
        &token,
        &drive,
        &root,
        "n2.bin",
        &vec![9u8; 4_194_305],
    );
    assert_eq!(over.status, 413);
    assert!(fake.child(&drive, &root, "n2.bin").is_none());
    assert_eq!(fake.writes(), 2);

    // A session is not held to it: a 4 MiB + 1 byte file in one last piece.
    let opened = send(
        &fake,
        "POST",
        &format!("/v1.0/drives/{drive}/items/{root}:/n3.bin:/createUploadSession"),
        &token,
        &[JSON],
        b"{}",
    );
    let url = opened.json()["uploadUrl"].as_str().unwrap().to_owned();
    let at = url.strip_prefix(&fake.download_base()).unwrap();
    let body = vec![9u8; 4_194_305];
    let done = call(
        fake.download_addr(),
        "PUT",
        at,
        &[("Content-Range", "bytes 0-4194304/4194305")],
        &body,
    );
    assert_eq!(done.status, 201);
}

#[test]
fn forbidden_names_are_400_too_large_is_413_and_checked_out_is_423() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let token = writer(&fake);

    for name in [
        "a%2A.txt",
        "a%3A.txt",
        "a%3C.txt",
        "a%3E.txt",
        "a%3F.txt",
        "a%7C.txt",
        "a%22.txt",
        "a%5C.txt",
        "dot.",
        "space%20",
        ".lock",
        "notes.lock",
        "x_vti_y",
        "Desktop.ini",
    ] {
        let reply = put_new(&fake, &token, &drive, &root, name, b"x");
        assert_eq!(reply.status, 400, "{name}");
        assert_eq!(reply.json()["error"]["code"], "invalidRequest");
    }
    let folder = send(
        &fake,
        "POST",
        &format!("/v1.0/drives/{drive}/items/{root}/children"),
        &token,
        &[JSON],
        br#"{"name":"bad?","folder":{}}"#,
    );
    assert_eq!(folder.status, 400);
    let id = fake.add_file(&drive, &root, "ok.txt", b"ok").unwrap();
    let rename = send(
        &fake,
        "PATCH",
        &format!("/v1.0/drives/{drive}/items/{id}"),
        &token,
        &[JSON],
        br#"{"name":"ok."}"#,
    );
    assert_eq!(rename.status, 400);
    assert_eq!(fake.writes(), 0);

    fake.set_max_file_size(10);
    let big = put_new(&fake, &token, &drive, &root, "big.bin", &[7; 11]);
    assert_eq!(big.status, 413);
    assert_eq!(big.json()["error"]["code"], "maxFileSizeExceeded");
    assert_eq!(
        put_new(&fake, &token, &drive, &root, "small.bin", &[7; 10]).status,
        201
    );
    assert_eq!(put_to(&fake, &token, &drive, &id, &[7; 11]).status, 413);

    fake.set_checked_out_by(&drive, &id, Some("Someone Else"));
    assert_eq!(put_to(&fake, &token, &drive, &id, b"x").status, 423);
    let rename = send(
        &fake,
        "PATCH",
        &format!("/v1.0/drives/{drive}/items/{id}"),
        &token,
        &[JSON],
        br#"{"name":"renamed.txt"}"#,
    );
    assert_eq!(rename.status, 423);
    let delete = send(
        &fake,
        "DELETE",
        &format!("/v1.0/drives/{drive}/items/{id}"),
        &token,
        &[],
        b"",
    );
    assert_eq!(delete.status, 423);
    assert_eq!(fake.content(&drive, &id).unwrap(), b"ok");
}

#[test]
fn upload_session_takes_320k_multiples_and_no_token() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let token = writer(&fake);
    let data: Vec<u8> = (0..600_000u32)
        .map(|n| u8::try_from(n % 251).unwrap())
        .collect();
    let open = |name: &str| {
        let reply = send(
            &fake,
            "POST",
            &format!("/v1.0/drives/{drive}/items/{root}:/{name}:/createUploadSession"),
            &token,
            &[JSON],
            br#"{"item":{"@microsoft.graph.conflictBehavior":"fail"}}"#,
        );
        assert_eq!(reply.status, 200);
        let url = reply.json()["uploadUrl"].as_str().unwrap().to_owned();
        // On the download port, which stands for SharePoint's own host.
        url.strip_prefix(&fake.download_base()).unwrap().to_owned()
    };
    let piece = |at: &str, from: usize, to: usize, headers: &[(&str, &str)]| {
        let range = format!("bytes {from}-{}/600000", to - 1);
        let mut all = vec![("Content-Range", range.as_str())];
        all.extend_from_slice(headers);
        call(fake.download_addr(), "PUT", at, &all, &data[from..to])
    };

    let at = open("big.bin");
    // 300,000 is not a multiple of 327,680, and it is not the last piece.
    assert_eq!(piece(&at, 0, 300_000, &[]).status, 400);
    let first = piece(&at, 0, 327_680, &[]);
    assert_eq!(first.status, 202);
    assert_eq!(first.json()["nextExpectedRanges"][0], "327680-");
    // A piece that does not start where the last one ended.
    assert_eq!(piece(&at, 400_000, 600_000, &[]).status, 416);
    let last = piece(&at, 327_680, 600_000, &[]);
    assert_eq!(last.status, 201);
    let id = last.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(fake.content(&drive, &id).unwrap(), data);
    assert_eq!(
        last.json()["file"]["hashes"]["quickXorHash"],
        quickxor::hash_bytes(&data).as_str()
    );
    assert_eq!(fake.child(&drive, &root, "BIG.bin"), Some(id.clone()));
    assert_eq!(fake.seen().download_token_faults, 0);
    // Only the finished upload is a write.
    assert_eq!(fake.writes(), 1);

    // The session is gone once it is done.
    assert_eq!(piece(&at, 0, 327_680, &[]).status, 404);

    // The name is taken, as the session was opened to fail on it.
    let again = send(
        &fake,
        "POST",
        &format!("/v1.0/drives/{drive}/items/{root}:/BIG.bin:/createUploadSession"),
        &token,
        &[JSON],
        br#"{"item":{"@microsoft.graph.conflictBehavior":"fail"}}"#,
    );
    assert_eq!(again.status, 409);

    // A session on an existing file replaces it: 200, and a version.
    let replace = send(
        &fake,
        "POST",
        &format!("/v1.0/drives/{drive}/items/{id}/createUploadSession"),
        &token,
        &[JSON],
        b"{}",
    );
    assert_eq!(replace.status, 200);
    let url = replace.json()["uploadUrl"].as_str().unwrap().to_owned();
    let at = url.strip_prefix(&fake.download_base()).unwrap().to_owned();
    let small = call(
        fake.download_addr(),
        "PUT",
        &at,
        &[("Content-Range", "bytes 0-2/3")],
        b"new",
    );
    assert_eq!(small.status, 200);
    assert_eq!(fake.content(&drive, &id).unwrap(), b"new");
    assert_eq!(fake.versions(&drive, &id).len(), 2);

    // A token sent to the upload address is a fault.
    let at = open("tokened.bin");
    let range = "bytes 0-0/1";
    let sent = call(
        fake.download_addr(),
        "PUT",
        &at,
        &[("Content-Range", range), ("Authorization", "Bearer x")],
        b"z",
    );
    assert_eq!(sent.status, 201);
    assert_eq!(fake.seen().download_token_faults, 1);

    // Over the largest file: refused at the first piece.
    fake.set_max_file_size(1000);
    let at = open("huge.bin");
    assert_eq!(piece(&at, 0, 327_680, &[]).status, 413);
    assert!(fake.child(&drive, &root, "huge.bin").is_none());
}

#[test]
fn patch_moves_a_folder_in_one_call() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let a = fake.add_folder(&drive, &root, "A").unwrap();
    let b = fake.add_folder(&drive, &root, "B").unwrap();
    let inner = fake.add_folder(&drive, &a, "Inner").unwrap();
    let file = fake.add_file(&drive, &inner, "f.txt", b"x").unwrap();
    let token = writer(&fake);
    let patch = |id: &str, body: &str| {
        send(
            &fake,
            "PATCH",
            &format!("/v1.0/drives/{drive}/items/{id}"),
            &token,
            &[JSON],
            body.as_bytes(),
        )
    };

    let moved = patch(&a, &format!(r#"{{"parentReference":{{"id":"{b}"}}}}"#));
    assert_eq!(moved.status, 200);
    assert_eq!(moved.json()["parentReference"]["id"], b.as_str());
    assert_eq!(fake.writes(), 1);
    // The folder went whole: what is under it is where it was, under the folder.
    assert_eq!(fake.child(&drive, &b, "a"), Some(a.clone()));
    assert!(fake.child(&drive, &root, "A").is_none());
    assert_eq!(fake.child(&drive, &a, "inner"), Some(inner.clone()));
    assert_eq!(fake.child(&drive, &inner, "f.txt"), Some(file.clone()));
    let page = get(&fake, &token, &format!("/v1.0/drives/{drive}/items/{file}")).json();
    assert!(
        page["webUrl"]
            .as_str()
            .unwrap()
            .ends_with("/B/A/Inner/f.txt"),
        "{}",
        page["webUrl"]
    );

    // Not into itself, nor into what is under it.
    assert_eq!(
        patch(&a, &format!(r#"{{"parentReference":{{"id":"{a}"}}}}"#)).status,
        400
    );
    assert_eq!(
        patch(&a, &format!(r#"{{"parentReference":{{"id":"{inner}"}}}}"#)).status,
        400
    );
    // Not into a file, nor to a place that is not there.
    assert_eq!(
        patch(&a, &format!(r#"{{"parentReference":{{"id":"{file}"}}}}"#)).status,
        404
    );
    // Nothing named to change.
    assert_eq!(patch(&a, "{}").status, 400);

    // A case-only rename is one patch, and the eTag moves.
    let report = fake.add_file(&drive, &root, "report.docx", b"r").unwrap();
    let before = get(
        &fake,
        &token,
        &format!("/v1.0/drives/{drive}/items/{report}"),
    )
    .json();
    let renamed = patch(&report, r#"{"name":"Report.docx"}"#);
    assert_eq!(renamed.status, 200);
    assert_eq!(renamed.json()["name"], "Report.docx");
    assert_ne!(renamed.json()["eTag"], before["eTag"]);
    assert_eq!(
        fake.child(&drive, &root, "REPORT.DOCX"),
        Some(report.clone())
    );

    // A name another item has, in any case, is taken.
    assert_eq!(patch(&report, r#"{"name":"b"}"#).status, 409);
    // The same name under another folder is free.
    let into = patch(
        &report,
        &format!(r#"{{"name":"B","parentReference":{{"id":"{inner}"}}}}"#),
    );
    assert_eq!(into.status, 200);
    assert_eq!(fake.child(&drive, &inner, "b"), Some(report));
}

#[test]
fn delete_goes_to_recycle_bin_permanent_delete_does_not() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let folder = fake.add_folder(&drive, &root, "F").unwrap();
    let inside = fake.add_file(&drive, &folder, "in.txt", b"i").unwrap();
    let x = fake.add_file(&drive, &root, "x.txt", b"x").unwrap();
    let y = fake.add_file(&drive, &root, "y.txt", b"y").unwrap();
    let token = writer(&fake);
    let item = |id: &str| format!("/v1.0/drives/{drive}/items/{id}");

    assert_eq!(
        send(&fake, "DELETE", &item(&x), &token, &[], b"").status,
        204
    );
    assert_eq!(fake.recycle_bin(&drive), vec![x.clone()]);
    assert_eq!(get(&fake, &token, &item(&x)).status, 404);
    assert!(fake.content(&drive, &x).is_none());
    // Gone is gone.
    assert_eq!(
        send(&fake, "DELETE", &item(&x), &token, &[], b"").status,
        404
    );

    // A folder goes with what is in it; the folder is what is in the bin.
    assert_eq!(
        send(&fake, "DELETE", &item(&folder), &token, &[], b"").status,
        204
    );
    assert_eq!(fake.recycle_bin(&drive), vec![x.clone(), folder.clone()]);
    assert_eq!(get(&fake, &token, &item(&inside)).status, 404);

    let purge = |id: &str| {
        send(
            &fake,
            "POST",
            &format!("{}/permanentDelete", item(id)),
            &token,
            &[],
            b"",
        )
    };
    assert_eq!(purge(&y).status, 204);
    assert_eq!(fake.recycle_bin(&drive), vec![x.clone(), folder]);
    assert_eq!(get(&fake, &token, &item(&y)).status, 404);
    assert_eq!(purge(&y).status, 404);

    // The delta says both are deleted.
    let (items, _, _) = run_delta(
        &fake,
        &token,
        &format!("/v1.0/drives/{drive}/root/delta?token=t1"),
    );
    assert!(
        items
            .iter()
            .any(|i| i["id"] == y.as_str() && i["deleted"].is_object())
    );

    // The tenant can forbid it; an ordinary delete is still fine.
    let z = fake.add_file(&drive, &root, "z.txt", b"z").unwrap();
    fake.set_permanent_delete(false);
    assert_eq!(purge(&z).status, 403);
    assert_eq!(fake.content(&drive, &z).unwrap(), b"z");
    assert_eq!(
        send(&fake, "DELETE", &item(&z), &token, &[], b"").status,
        204
    );
    assert!(fake.recycle_bin(&drive).contains(&z));
    // The root stays.
    assert_eq!(
        send(&fake, "DELETE", &item(&root), &token, &[], b"").status,
        400
    );
}

#[test]
fn version_content_redirects_to_download_port() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let id = fake.add_file(&drive, &root, "v.txt", b"old").unwrap();
    let token = writer(&fake);
    assert_eq!(put_to(&fake, &token, &drive, &id, b"newer").status, 200);
    assert!(fake.set_content(&drive, &id, b"newest"));
    let item = format!("/v1.0/drives/{drive}/items/{id}");

    let listed = get(&fake, &token, &format!("{item}/versions")).json();
    let versions = listed["value"].as_array().unwrap();
    let ids: Vec<&str> = versions.iter().map(|v| v["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["3.0", "2.0", "1.0"]);
    let sizes: Vec<u64> = versions
        .iter()
        .map(|v| v["size"].as_u64().unwrap())
        .collect();
    assert_eq!(sizes, [6, 5, 3]);
    assert!(versions[0]["lastModifiedDateTime"].is_string());
    assert!(versions[0]["lastModifiedBy"]["user"]["displayName"].is_string());
    // No hash and no file facet.
    assert!(!listed.to_string().contains("quickXorHash"));
    assert!(versions[0].get("file").is_none());

    let redirect = get(&fake, &token, &format!("{item}/versions/1.0/content"));
    assert_eq!(redirect.status, 302);
    let location = redirect.header("location").unwrap().to_owned();
    let path = location.strip_prefix(&fake.download_base()).unwrap();
    assert!(path.starts_with("/download/"));
    // The download port needs no token, and gives the old bytes.
    let old = call(fake.download_addr(), "GET", path, &[], b"");
    assert_eq!(old.status, 200);
    assert_eq!(old.body, b"old");
    assert_eq!(fake.seen().download_token_faults, 0);
    let middle = get(&fake, &token, &format!("{item}/versions/2.0/content"));
    let path = middle.header("location").unwrap().to_owned();
    let path = path.strip_prefix(&fake.download_base()).unwrap();
    assert_eq!(
        call(fake.download_addr(), "GET", path, &[], b"").body,
        b"newer"
    );

    // SharePoint's version limit drops the oldest; the current one always stays.
    assert!(fake.trim_versions(&drive, &id, 2));
    assert_eq!(
        fake.versions(&drive, &id),
        vec![("3.0".to_owned(), 6), ("2.0".to_owned(), 5)]
    );
    assert_eq!(
        get(&fake, &token, &format!("{item}/versions/1.0/content")).status,
        404
    );
    assert!(fake.trim_versions(&drive, &id, 0));
    assert_eq!(fake.versions(&drive, &id), vec![("3.0".to_owned(), 6)]);
    assert!(!fake.trim_versions(&drive, "01NOSUCH", 1));
}

#[test]
fn strict_settings_show_in_publication() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let token = writer(&fake);
    let mut n = 0;
    let mut upload = |settings: FakeSettings| {
        assert!(fake.set_library_settings(&drive, settings));
        n += 1;
        let reply = put_new(&fake, &token, &drive, &root, &format!("f{n}.txt"), b"x");
        assert_eq!(reply.status, 201);
        reply.json()
    };
    let moderation = |item: &Value| {
        let id = item["id"].as_str().unwrap();
        let reply = get(
            &fake,
            &token,
            &format!("/v1.0/drives/{drive}/items/{id}/listItem?$expand=fields"),
        );
        assert_eq!(reply.status, 200);
        reply.json()["fields"]["_ModerationStatus"].clone()
    };

    let plain = upload(FakeSettings::default());
    assert_eq!(plain["publication"]["level"], "published");
    assert_eq!(plain["publication"]["versionId"], "1.0");
    assert_eq!(moderation(&plain), 0);

    let checked_out = upload(FakeSettings {
        check_out: true,
        ..FakeSettings::default()
    });
    assert_eq!(checked_out["publication"]["level"], "checkout");

    let required = upload(FakeSettings {
        required_column: true,
        ..FakeSettings::default()
    });
    assert_eq!(required["publication"]["level"], "checkout");

    let minor = upload(FakeSettings {
        minor_versions: true,
        ..FakeSettings::default()
    });
    assert_eq!(minor["publication"]["versionId"], "0.1");
    assert_eq!(minor["publication"]["level"], "published");

    let approval = upload(FakeSettings {
        approval: true,
        ..FakeSettings::default()
    });
    assert_eq!(approval["publication"]["level"], "published");
    assert_eq!(moderation(&approval), 2);
    // The earlier files keep what they were given.
    assert_eq!(moderation(&plain), 0);

    // The library's columns say whether one is required.
    let columns = |expand: &str| {
        get(
            &fake,
            &token,
            &format!("/v1.0/drives/{drive}/list?$expand={expand}"),
        )
        .json()
    };
    let required_flags = |list: &Value| -> Vec<bool> {
        list["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["required"].as_bool().unwrap())
            .collect()
    };
    fake.set_library_settings(&drive, FakeSettings::default());
    // Only the built-in Name column is required, as in every library.
    assert_eq!(
        required_flags(&columns("columns"))
            .iter()
            .filter(|r| **r)
            .count(),
        1
    );
    fake.set_library_settings(
        &drive,
        FakeSettings {
            required_column: true,
            ..FakeSettings::default()
        },
    );
    assert_eq!(
        required_flags(&columns("columns"))
            .iter()
            .filter(|r| **r)
            .count(),
        2
    );
    // Only when asked for.
    assert!(columns("fields")["columns"].is_null());
    assert!(!fake.set_library_settings("b!nosuchdrive", FakeSettings::default()));
}

#[test]
fn away_closes_every_connection() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let id = fake.add_file(&drive, &root, "a.txt", b"a").unwrap();
    let token = writer(&fake);
    let at = format!("/v1.0/drives/{drive}/items/{id}");
    let answered = fake.log().len();

    fake.set_away(Some(AwayMode::Unreachable));
    for addr in [fake.graph_addr(), fake.download_addr()] {
        assert!(heard_nothing(addr, "GET", &at, &[], b"").is_empty());
        assert!(heard_nothing(addr, "PUT", &format!("{at}/content"), &[], b"x").is_empty());
    }
    // A closed connection is no answer: nothing was written, nothing is in the log.
    assert_eq!(fake.log().len(), answered);
    assert_eq!(fake.content(&drive, &id).unwrap(), b"a");

    fake.set_away(Some(AwayMode::Throttled(30)));
    let busy = get(&fake, &token, &at);
    assert_eq!(busy.status, 503);
    assert_eq!(busy.header("retry-after"), Some("30"));
    let busy = call(fake.download_addr(), "GET", "/download/x", &[], b"");
    assert_eq!(busy.status, 503);
    assert_eq!(busy.header("retry-after"), Some("30"));
    assert_eq!(put_to(&fake, &token, &drive, &id, b"b").status, 503);
    assert_eq!(fake.content(&drive, &id).unwrap(), b"a");
    assert_eq!(fake.seen().throttled, 3);

    fake.set_away(None);
    assert_eq!(get(&fake, &token, &at).status, 200);
    assert_eq!(put_to(&fake, &token, &drive, &id, b"b").status, 200);
}

#[test]
fn lost_answer_still_writes() {
    let fake = FakeGraph::start(Config::default()).unwrap();
    let (drive, root) = library(&fake);
    let existing = fake.add_file(&drive, &root, "a.txt", b"a").unwrap();
    let token = writer(&fake);

    fake.lose_next_answer();
    // A read is not a write: it is answered, and the loss waits for the next write.
    let item = format!("/v1.0/drives/{drive}/items/{existing}");
    assert_eq!(get(&fake, &token, &item).status, 200);
    // So is a write that is refused.
    assert_eq!(
        put_new(&fake, &token, &drive, &root, "bad%3F", b"x").status,
        400
    );
    assert_eq!(fake.writes(), 0);

    let auth = format!("Bearer {token}");
    let seen = heard_nothing(
        fake.graph_addr(),
        "PUT",
        &format!(
            "/v1.0/drives/{drive}/items/{root}:/made.txt:/content?@microsoft.graph.conflictBehavior=fail"
        ),
        &[("Authorization", auth.as_str())],
        b"made",
    );
    assert!(seen.is_empty(), "the client saw an answer");
    assert_eq!(fake.writes(), 1);
    let id = fake
        .child(&drive, &root, "made.txt")
        .expect("the item was made");
    assert_eq!(fake.content(&drive, &id).unwrap(), b"made");

    // It happens once: the retry meets the item it made, and is answered.
    let retry = put_new(&fake, &token, &drive, &root, "made.txt", b"made");
    assert_eq!(retry.status, 409);
    assert_eq!(fake.writes(), 1);
    assert_eq!(put_to(&fake, &token, &drive, &existing, b"b").status, 200);
    assert_eq!(fake.writes(), 2);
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
