//! A fake Microsoft Graph for tests and development: `cargo xtask fake-graph --port <n> [--files
//! <n>]`, and started in-process by the server's tests.
//!
//! It keeps one tenant in memory and answers, on 127.0.0.1 only, the part of Microsoft Graph
//! (and of the sign-in service) that ShareCraft's SharePoint libraries use. Drives and items are
//! read-write for an app whose site grant is `write`, `owner` or `fullcontrol` (see "writes"
//! below); the sign-in and directory side (`fake_graph_directory.rs`) also takes writes:
//!
//! ```text
//! graph port
//!   POST /{tenant}/oauth2/v2.0/token        client credentials -> a token for a set time;
//!                                           the device-code grant -> a delegated token
//!   POST /{tenant}/oauth2/v2.0/devicecode   a device code and a user code
//!   GET  /{name}.onmicrosoft.com/v2.0/.well-known/openid-configuration   the tenant's issuer
//!   GET  /_vti_bin/client.svc               401, WWW-Authenticate: Bearer realm="<tenant>"
//!   GET  /v1.0/sites/{host}:/sites/{name}[:/drives]   and   /v1.0/sites/{id}/drives
//!   GET  /v1.0/drives/{id}                  403 while the site is not granted; sharePointIds
//!                                           when $select names them
//!   GET  /v1.0/drives/{id}/root             the root folder
//!   GET  /v1.0/shares/u!{base64url}/driveItem
//!   GET  /v1.0/drives/{id}/root/delta       pages, nextLink, deltaLink, 410
//!   GET  /v1.0/drives/{d}/items/{i}         with @microsoft.graph.downloadUrl
//!   (directory, delegated tokens only: see fake_graph_directory.rs)
//!   GET  /v1.0/servicePrincipals(appId='..')            Graph's, or a new app's
//!   POST /v1.0/servicePrincipals                        201, or 409
//!   GET  /v1.0/servicePrincipals/{id}/appRoleAssignments
//!   POST /v1.0/servicePrincipals/{graph}/appRoleAssignedTo
//!   PATCH /v1.0/applications(uniqueName='..')           Prefer: create-if-missing
//!   GET  /v1.0/applications(uniqueName='..') | (appId='..') | /{id} | ?$filter=displayName eq '..'
//!   POST /v1.0/applications/{id}/addPassword | removePassword
//!   GET  /v1.0/sites/{host}:/sites/{name} | /sites/{host}   (app tokens too, as above)
//!   GET | POST /v1.0/sites/{id}/permissions
//!   PATCH /v1.0/sites/{id}/permissions/{perm}           raises or lowers a grant's role
//! writes (apps only; 403 unless the site grant is write, owner or fullcontrol; 423 for a
//! checked-out item; 400 invalidRequest for a name SharePoint forbids; 413 over the set size)
//!   GET  /v1.0/drives/{d}/items/{i}/versions            newest first, no hash
//!   GET  /v1.0/drives/{d}/items/{i}/versions/{v}/content   302 to the download port
//!   GET  /v1.0/drives/{d}/list?$expand=columns          a column is `required` when set
//!   GET  /v1.0/drives/{d}/items/{i}/listItem?$expand=fields   `_ModerationStatus`
//!   PUT  /v1.0/drives/{d}/items/{i}/content             If-Match mismatch: 412
//!   PUT  /v1.0/drives/{d}/items/{p}:/{name}:/content    a taken name (any case) with
//!                                                       conflictBehavior=fail: 409
//!   POST /v1.0/drives/{d}/items/{i}/createUploadSession   and  .../{p}:/{name}:/createUploadSession
//!   POST /v1.0/drives/{d}/items/{p}/children           a folder; 409 on a taken name
//!   PATCH /v1.0/drives/{d}/items/{i}                    name and/or parentReference.id
//!   DELETE /v1.0/drives/{d}/items/{i}                   to the recycle bin
//!   POST /v1.0/drives/{d}/items/{i}/permanentDelete     403 while not allowed
//!   (any write POST without Content-Length or Transfer-Encoding: 411, as SharePoint)
//! download port (stands in for {name}.sharepoint.com)
//!   GET  /download/{opaque}                 the bytes; needs no token
//!   PUT  /upload/{opaque}                   a piece of an upload session, with Content-Range;
//!                                           202, and 200 or 201 for the last; needs no token
//!                                           (an Authorization header is counted as a fault)
//! ```
//!
//! State is changed through the methods on [`FakeGraph`]: items are added, renamed, moved and
//! deleted, a site is granted or revoked, answers are throttled, tokens expire, a resync is
//! forced, downloads are cut or corrupted; device codes are approved or refused, apps and
//! secrets are made by hand, and lag and faults are set on the directory. File hashes are real
//! QuickXorHash values. Every write adds a version of the file; library settings (check out,
//! approval, minor versions, a required column) show in what an upload answers; the library
//! can be made unreachable or throttled (`set_away`), and the answer to a write can be lost
//! after the write was made (`lose_next_answer`).
//!
//! It reads HTTP/1.1 with `Content-Length` bodies only, which is all the client sends, and it
//! closes every connection after its answer. It uses the standard library and `serde_json`
//! only (a thread for each connection, as `fake_icap.rs` does), so the server's tests can
//! include this file as a module. The request log holds a method, a path and a status; it
//! never holds a header value or a query string. Every tenant id, client id and secret here is
//! made up.

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Map, Value, json};

#[path = "../../crates/server/src/quickxor.rs"]
pub mod quickxor;

#[path = "fake_graph_directory.rs"]
mod directory;
// What each user of this file needs differs: the command uses none of these by name.
#[allow(unused_imports)]
pub use directory::{Admin, DirStep, FakeApp, Lag, LagOf, Role};

/// The graph port `cargo xtask fake-graph` listens on unless `--port` names another.
const DEFAULT_PORT: u16 = 8210;
/// The files in the sample library unless `--files` names another number.
const DEFAULT_FILES: usize = 50;
/// The longest request head accepted.
const MAX_REQUEST: usize = 1 << 20;
/// The longest request body accepted (an upload piece of 10 MiB, and some).
const MAX_BODY: usize = 32 << 20;
/// An upload session's pieces, but the last, are a multiple of this many bytes (320 KiB).
const UPLOAD_MULTIPLE: u64 = 327_680;
/// The most a simple upload (a plain PUT of the content) may carry: 4 MiB.
const SIMPLE_UPLOAD_MAX: u64 = 4 * 1024 * 1024;
/// How long a connection may sit idle.
const IDLE: Duration = Duration::from_secs(30);
/// 2026-01-01T00:00:00Z; an item's modified time is this plus its change number in seconds.
const BASE_MTIME: i64 = 1_767_225_600;
/// The made-up test client id `cargo xtask fake-graph` prints.
const TEST_CLIENT_ID: &str = "5d1b7e42-3c9a-4f60-8e21-a7b4c0d9e3f5";
/// The made-up test tenant id.
const TEST_TENANT_ID: &str = "9f3c2a10-7b5d-4e8a-a1c4-2d6e8b0f1a37";

/// Who the fake tenant is and how it behaves to begin with.
#[derive(Clone, Debug)]
pub struct Config {
    /// The directory (tenant) id the token endpoint answers for.
    pub tenant_id: String,
    /// The application (client) id that may ask for a token.
    pub client_id: String,
    /// Its client secret.
    pub secret: String,
    /// The SharePoint host of the tenant, as in `contoso.sharepoint.com`.
    pub host: String,
    /// The one site that exists to begin with, granted to the application.
    pub site: String,
    /// How long a token lasts.
    pub token_lifetime: Duration,
    /// How many items a delta page holds.
    pub page_size: usize,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            tenant_id: TEST_TENANT_ID.to_owned(),
            client_id: TEST_CLIENT_ID.to_owned(),
            secret: "fake-client-secret-for-tests".to_owned(),
            host: "fake.sharepoint.com".to_owned(),
            site: "team".to_owned(),
            token_lifetime: Duration::from_secs(3600),
            page_size: 100,
        }
    }
}

/// How long a throttle lasts.
#[derive(Clone, Copy, Debug)]
pub enum Spell {
    /// For this many requests.
    Next(u32),
    /// For this long.
    For(Duration),
    /// For `then` requests, once `pass` more have been answered as usual.
    After { pass: u32, then: u32 },
}

/// What an item's own request (`GET /drives/{d}/items/{i}`) answers instead of the item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemFault {
    NotFound,
    Forbidden,
    Locked,
}

/// What happens to an item as its first download address is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    /// It gets permissions of its own.
    Restricted,
    /// SharePoint flags it as malware.
    Flagged,
    /// It is deleted.
    Deleted,
}

/// What goes wrong when an item's bytes are downloaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadFault {
    /// Sends the head and this many bytes, then closes the connection.
    CutAfter(usize),
    /// As `CutAfter`, for the first download only: the next ones are whole.
    CutOnce(usize),
    /// The first download is refused (403), as an address that has expired is; the next are whole.
    StaleOnce,
    /// As `StaleOnce`, and the moment the address is refused the item changes: a client that asks
    /// for a fresh address finds the item as it is then.
    StaleThen(Then),
    /// Sends the right number of bytes, but not the item's: the hash will not match.
    WrongBytes,
}

/// How the whole fake is unwell (`FakeGraph::set_away`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AwayMode {
    /// Every connection, on both ports, is closed without an answer.
    Unreachable,
    /// Every request is answered 503 with `Retry-After` this many seconds.
    Throttled(u32),
}

/// A library's settings that make an upload end up unpublished (`set_library_settings`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FakeSettings {
    /// Files must be checked out to be edited: an upload answers `publication.level` "checkout".
    pub check_out: bool,
    /// Content approval: an upload leaves `_ModerationStatus` at 2 (pending).
    pub approval: bool,
    /// Minor versions: an upload answers `publication.versionId` "0.1".
    pub minor_versions: bool,
    /// A column is required: as `check_out`, an upload answers "checkout".
    pub required_column: bool,
}

/// One answered request. A header value or a query string is never recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub method: String,
    pub path: String,
    pub status: u16,
    /// When the request arrived.
    pub at: Instant,
}

/// What the fake has counted since it started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// Requests to the token endpoint.
    pub token_requests: u64,
    /// Token requests refused.
    pub token_failures: u64,
    /// Downloads served.
    pub downloads: u64,
    /// Downloads that carried an `Authorization` header, which they never should.
    pub download_token_faults: u64,
    /// Requests answered 429 or 503 because of a throttle.
    pub throttled: u64,
    /// Connections closed unanswered while the fake is unreachable.
    pub unanswered: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Folder,
    Package,
}

struct Item {
    id: String,
    parent: Option<String>,
    name: String,
    kind: Kind,
    bytes: Vec<u8>,
    hash: Option<String>,
    /// The number of the last change to it, in its drive.
    seq: u64,
    version: u64,
    mtime: i64,
    deleted: bool,
    own_permissions: bool,
    /// The number of the last change of its permissions, in its drive (0: never).
    share_seq: u64,
    /// Who has the file checked out, if anyone (the `publication` facet).
    checked_out_by: Option<String>,
    malware: bool,
    fault: Option<ItemFault>,
    download_fault: Option<DownloadFault>,
    /// Every version of a file, oldest first, the current one last: id ("1.0", "2.0" ...),
    /// bytes and modified time. Empty for a folder.
    versions: Vec<(String, Vec<u8>, i64)>,
    /// `_ModerationStatus` of its list item: 0 approved, 2 pending.
    moderation: u8,
}

impl Item {
    fn new(
        id: String,
        parent: Option<String>,
        name: &str,
        kind: Kind,
        bytes: &[u8],
        seq: u64,
    ) -> Item {
        let mtime = BASE_MTIME + i64::try_from(seq).unwrap_or(0);
        let file = kind == Kind::File;
        Item {
            id,
            parent,
            name: name.to_owned(),
            kind,
            bytes: bytes.to_vec(),
            hash: file.then(|| quickxor::hash_bytes(bytes)),
            seq,
            version: 1,
            mtime,
            deleted: false,
            own_permissions: false,
            share_seq: 0,
            checked_out_by: None,
            malware: false,
            fault: None,
            download_fault: None,
            versions: if file {
                vec![("1.0".to_owned(), bytes.to_vec(), mtime)]
            } else {
                Vec::new()
            },
            moderation: 0,
        }
    }

    /// New bytes (and so a new hash) and a new version, "2.0" after "1.0".
    fn replace_bytes(&mut self, bytes: &[u8], mtime: i64) {
        let major = self
            .versions
            .last()
            .and_then(|(id, _, _)| id.split('.').next()?.parse::<u64>().ok())
            .unwrap_or(0);
        self.versions
            .push((format!("{}.0", major + 1), bytes.to_vec(), mtime));
        self.hash = Some(quickxor::hash_bytes(bytes));
        self.bytes = bytes.to_vec();
    }

    /// Whether a write is refused for it (423): checked out, or made to answer locked.
    fn locked(&self) -> bool {
        self.checked_out_by.is_some() || self.fault == Some(ItemFault::Locked)
    }

    /// The eTag a client sends back in `If-Match`; it changes with every change of the item.
    fn etag(&self) -> String {
        format!("\"{{{}}},{}\"", self.id, self.version)
    }
}

struct Drive {
    id: String,
    /// The SharePoint host its addresses are on.
    host: String,
    site: String,
    name: String,
    root: String,
    items: HashMap<String, Item>,
    /// The number of the latest change.
    seq: u64,
    next_item: u64,
    resync: bool,
    settings: FakeSettings,
    /// The ids of what was deleted, not permanently, in order.
    recycle: Vec<String>,
}

impl Drive {
    /// Adds an item under `parent`, counting it as a change, and returns its id.
    fn insert(&mut self, parent: &str, name: &str, kind: Kind, bytes: &[u8]) -> String {
        self.next_item += 1;
        self.seq += 1;
        let id = format!("01ITEM{:010}", self.next_item);
        self.items.insert(
            id.clone(),
            Item::new(
                id.clone(),
                Some(parent.to_owned()),
                name,
                kind,
                bytes,
                self.seq,
            ),
        );
        id
    }

    /// Applies `edit` (given the change's modified time) to a live item other than the root,
    /// counting it as a change.
    fn touch(&mut self, id: &str, edit: impl FnOnce(&mut Item, i64)) -> bool {
        if id == self.root {
            return false;
        }
        let next = self.seq + 1;
        let mtime = BASE_MTIME + i64::try_from(next).unwrap_or(0);
        match self.items.get_mut(id) {
            Some(item) if !item.deleted => {
                edit(item, mtime);
                item.seq = next;
                item.version += 1;
                item.mtime = mtime;
                self.seq = next;
                true
            }
            _ => false,
        }
    }

    /// The live item called `name` (in any case) under `parent`, other than `except`.
    fn sibling(&self, parent: &str, name: &str, except: &str) -> Option<&Item> {
        let wanted = name.to_lowercase();
        self.items.values().find(|i| {
            !i.deleted
                && i.id != except
                && i.parent.as_deref() == Some(parent)
                && i.name.to_lowercase() == wanted
        })
    }

    /// Deletes an item, and everything under it; each is reported with the `deleted` facet.
    /// With `bin` the item is in the recycle bin afterwards.
    fn remove(&mut self, id: &str, bin: bool) -> bool {
        if id == self.root || self.items.get(id).is_none_or(|i| i.deleted) {
            return false;
        }
        let mut doomed = vec![id.to_owned()];
        let mut at = 0;
        while let Some(current) = doomed.get(at).cloned() {
            at += 1;
            let mut children: Vec<String> = self
                .items
                .values()
                .filter(|i| !i.deleted && i.parent.as_deref() == Some(current.as_str()))
                .map(|i| i.id.clone())
                .collect();
            children.sort();
            doomed.extend(children);
        }
        for doomed_id in doomed {
            self.seq += 1;
            let seq = self.seq;
            if let Some(item) = self.items.get_mut(&doomed_id) {
                item.deleted = true;
                item.seq = seq;
                item.version += 1;
                item.mtime = BASE_MTIME + i64::try_from(seq).unwrap_or(0);
            }
        }
        if bin {
            self.recycle.push(id.to_owned());
        }
        true
    }
}

/// Where the pieces of an upload session end up.
enum Dest {
    /// The bytes of this file.
    Item(String),
    /// A new file called `name` under `parent`.
    New { parent: String, name: String },
}

impl Dest {
    fn at(&self) -> At<'_> {
        match self {
            Dest::Item(id) => At::Item(id),
            Dest::New { parent, name } => At::New { parent, name },
        }
    }
}

/// An upload session: the pieces so far.
struct Session {
    drive: String,
    dest: Dest,
    /// A taken name fails (409) instead of being replaced.
    fail: bool,
    received: Vec<u8>,
    total: Option<u64>,
}

struct Site {
    name: String,
    id: String,
    /// The applications that may read it, by app id.
    grants: Vec<directory::Grant>,
}

/// What a token was issued to.
#[derive(Clone)]
enum TokenKind {
    /// An application, by app id (client credentials).
    App(String),
    /// A person who signed in with a device code.
    Delegated(directory::Delegated),
}

struct Token {
    expires: Instant,
    kind: TokenKind,
}

enum Remaining {
    Requests(u32),
    Until(Instant),
    /// Requests still let through, then requests throttled.
    After(u32, u32),
}

struct Throttle {
    status: u16,
    retry_after: u32,
    remaining: Remaining,
}

struct State {
    config: Config,
    sites: Vec<Site>,
    drives: BTreeMap<String, Drive>,
    tokens: HashMap<String, Token>,
    /// The device codes, apps, secrets and faults of the directory side.
    dir: directory::Dir,
    /// Download paths handed out: the opaque part to the drive and item it serves, and the
    /// version of it when it is not the current one.
    downloads: HashMap<String, (String, String, Option<String>)>,
    /// Open upload sessions, by the opaque part of their address.
    sessions: HashMap<String, Session>,
    throttle: Option<Throttle>,
    away: Option<AwayMode>,
    /// Whether `permanentDelete` is allowed (it is, to begin with).
    permanent_delete: bool,
    /// Bytes the rest of the site holds (other libraries, versions, recycle bin), which a
    /// drive's `quota.used` counts as SharePoint's does.
    other_site_storage: usize,
    /// The largest file a write may make (413 over it).
    max_file_size: Option<u64>,
    /// The next write is made, and its answer is lost.
    lose_next: bool,
    /// The next simple write's answer carries another QuickXorHash, as when SharePoint rewrites
    /// the file on upload.
    rewrite_next: bool,
    /// A status every content write onto an existing file is answered with instead.
    replace_status: Option<u16>,
    /// One-time answers for the next content writes onto an existing file, in order; a 404 also
    /// deletes the item first, as when it is deleted there between a read and the write.
    replace_answers: std::collections::VecDeque<u16>,
    /// A status every delete is answered with instead.
    delete_status: Option<u16>,
    /// Writes answered 2xx.
    writes: u64,
    /// Each write answered 2xx, in order: its method and the id of the item it made or touched.
    written: Vec<(String, String)>,
    repeat_items: bool,
    /// Whether `/_vti_bin/client.svc` names the tenant in its `WWW-Authenticate` answer.
    realm: bool,
    log: Vec<LogEntry>,
    seen: Seen,
    counter: u64,
}

/// What a request handler needs to know about where it runs.
struct Context {
    graph_base: String,
    download_base: String,
}

struct Shared {
    state: Mutex<State>,
    context: Context,
    stopping: AtomicBool,
    connections: Mutex<Vec<TcpStream>>,
}

impl Shared {
    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }
}

/// A running fake Graph; stopped when dropped.
pub struct FakeGraph {
    graph: SocketAddr,
    download: SocketAddr,
    shared: Arc<Shared>,
    acceptors: Vec<JoinHandle<()>>,
}

impl FakeGraph {
    /// Starts a fake Graph on two free loopback ports, with the one site in `config`.
    ///
    /// # Errors
    /// A port cannot be bound.
    pub fn start(config: Config) -> std::io::Result<FakeGraph> {
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        FakeGraph::start_on(config, any, any)
    }

    /// Starts a fake Graph with its graph and download ports bound as given (loopback only).
    ///
    /// # Errors
    /// A port cannot be bound, or an address is not on loopback.
    pub fn start_on(
        config: Config,
        graph: SocketAddr,
        download: SocketAddr,
    ) -> std::io::Result<FakeGraph> {
        if !graph.ip().is_loopback() || !download.ip().is_loopback() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "the fake Graph listens on loopback only",
            ));
        }
        let graph_listener = TcpListener::bind(graph)?;
        let download_listener = TcpListener::bind(download)?;
        graph_listener.set_nonblocking(true)?;
        download_listener.set_nonblocking(true)?;
        let graph = graph_listener.local_addr()?;
        let download = download_listener.local_addr()?;
        let site = Site {
            name: config.site.clone(),
            id: site_id(&config.host, &config.site),
            grants: vec![directory::Grant::now(&config.client_id)],
        };
        // The tenant's root site, found by host alone; nothing is granted on it.
        let root = Site {
            name: String::new(),
            id: site_id(&config.host, ""),
            grants: Vec::new(),
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                config,
                sites: vec![site, root],
                drives: BTreeMap::new(),
                tokens: HashMap::new(),
                dir: directory::Dir::new(),
                downloads: HashMap::new(),
                sessions: HashMap::new(),
                throttle: None,
                away: None,
                permanent_delete: true,
                other_site_storage: 0,
                max_file_size: None,
                lose_next: false,
                rewrite_next: false,
                replace_status: None,
                replace_answers: std::collections::VecDeque::new(),
                delete_status: None,
                writes: 0,
                written: Vec::new(),
                repeat_items: false,
                realm: true,
                log: Vec::new(),
                seen: Seen::default(),
                counter: 0,
            }),
            context: Context {
                graph_base: format!("http://{graph}"),
                download_base: format!("http://{download}"),
            },
            stopping: AtomicBool::new(false),
            connections: Mutex::new(Vec::new()),
        });
        let mut acceptors = Vec::new();
        for (listener, port) in [
            (graph_listener, Port::Graph),
            (download_listener, Port::Download),
        ] {
            let shared = Arc::clone(&shared);
            acceptors.push(thread::spawn(move || accept(&listener, &shared, port)));
        }
        Ok(FakeGraph {
            graph,
            download,
            shared,
            acceptors,
        })
    }

    /// The address of the graph (and sign-in) port.
    #[must_use]
    pub fn graph_addr(&self) -> SocketAddr {
        self.graph
    }

    /// The address of the download port.
    #[must_use]
    pub fn download_addr(&self) -> SocketAddr {
        self.download
    }

    /// `http://127.0.0.1:<port>` of the graph port: both the Graph base and the sign-in base.
    #[must_use]
    pub fn graph_base(&self) -> String {
        self.shared.context.graph_base.clone()
    }

    /// `http://127.0.0.1:<port>` of the download port.
    #[must_use]
    pub fn download_base(&self) -> String {
        self.shared.context.download_base.clone()
    }

    /// The tenant, client and host settings now in force.
    #[must_use]
    pub fn config(&self) -> Config {
        self.state().config.clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// What it has counted so far.
    #[must_use]
    pub fn seen(&self) -> Seen {
        self.state().seen
    }

    /// Every request answered so far, in order.
    #[must_use]
    pub fn log(&self) -> Vec<LogEntry> {
        self.state().log.clone()
    }

    // ---- sites and drives ---------------------------------------------------------------

    /// Adds a site, granted to the application; false when it exists.
    pub fn add_site(&self, name: &str) -> bool {
        let mut st = self.state();
        if st.sites.iter().any(|s| s.name.eq_ignore_ascii_case(name)) {
            return false;
        }
        let id = site_id(&st.config.host, name);
        let grants = vec![directory::Grant::now(&st.config.client_id)];
        st.sites.push(Site {
            name: name.to_owned(),
            id,
            grants,
        });
        true
    }

    /// Grants the application to the site (`Sites.Selected`); false when there is no such site.
    pub fn grant(&self, site: &str) -> bool {
        self.set_granted(site, true)
    }

    /// Sets the role of the application's grant on the site (`read`, `write`, `owner` or
    /// `fullcontrol`), as an administrator does through the directory; false when there is no
    /// such site or the application is not granted on it. Writes need `write` or more.
    pub fn set_grant_role(&self, site: &str, role: &str) -> bool {
        let mut st = self.state();
        let client = st.config.client_id.clone();
        st.sites
            .iter_mut()
            .find(|s| s.name.eq_ignore_ascii_case(site))
            .and_then(|s| s.grants.iter_mut().find(|g| g.app_id == client))
            .map(|g| g.role = role.to_owned())
            .is_some()
    }

    /// Takes the grant away: the site's drives answer 403 until it is granted again.
    pub fn revoke(&self, site: &str) -> bool {
        self.set_granted(site, false)
    }

    /// Grants or revokes the application of `Config::client_id`.
    fn set_granted(&self, site: &str, granted: bool) -> bool {
        let mut st = self.state();
        let client = st.config.client_id.clone();
        match st
            .sites
            .iter_mut()
            .find(|s| s.name.eq_ignore_ascii_case(site))
        {
            Some(found) => {
                found.grants.retain(|g| g.app_id != client);
                if granted {
                    found.grants.push(directory::Grant::now(&client));
                }
                true
            }
            None => false,
        }
    }

    /// Adds a document library to a site and returns its drive id.
    pub fn add_drive(&self, site: &str, name: &str) -> Option<String> {
        let mut st = self.state();
        let site = st
            .sites
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(site))?
            .name
            .clone();
        st.counter += 1;
        let number = st.counter;
        let id = format!("b!fakedrive{number:04}");
        let root = format!("01ROOT{number:04}");
        let mut items = HashMap::new();
        items.insert(
            root.clone(),
            Item::new(root.clone(), None, "root", Kind::Folder, &[], 1),
        );
        let host = st.config.host.clone();
        st.drives.insert(
            id.clone(),
            Drive {
                id: id.clone(),
                host,
                site,
                name: name.to_owned(),
                root,
                items,
                seq: 1,
                next_item: 0,
                resync: false,
                settings: FakeSettings::default(),
                recycle: Vec::new(),
            },
        );
        Some(id)
    }

    /// The id of a drive's root folder.
    pub fn root_id(&self, drive: &str) -> Option<String> {
        self.state().drives.get(drive).map(|d| d.root.clone())
    }

    // ---- items ---------------------------------------------------------------------------

    /// Adds a file under `parent` and returns its item id.
    pub fn add_file(&self, drive: &str, parent: &str, name: &str, bytes: &[u8]) -> Option<String> {
        self.add(drive, parent, name, Kind::File, bytes)
    }

    /// Adds a folder under `parent` and returns its item id.
    pub fn add_folder(&self, drive: &str, parent: &str, name: &str) -> Option<String> {
        self.add(drive, parent, name, Kind::Folder, &[])
    }

    /// Adds a OneNote notebook (a package) under `parent` and returns its item id.
    pub fn add_package(&self, drive: &str, parent: &str, name: &str) -> Option<String> {
        self.add(drive, parent, name, Kind::Package, &[])
    }

    fn add(
        &self,
        drive: &str,
        parent: &str,
        name: &str,
        kind: Kind,
        bytes: &[u8],
    ) -> Option<String> {
        let mut st = self.state();
        let drive = st.drives.get_mut(drive)?;
        let under = drive.items.get(parent)?;
        if under.deleted || under.kind != Kind::Folder {
            return None;
        }
        Some(drive.insert(parent, name, kind, bytes))
    }

    /// Renames an item. Its children are not reported again, as with SharePoint.
    pub fn rename(&self, drive: &str, id: &str, name: &str) -> bool {
        self.change(drive, id, |item| item.name = name.to_owned())
    }

    /// Moves an item under another folder of the same drive.
    pub fn move_to(&self, drive: &str, id: &str, parent: &str) -> bool {
        {
            let st = self.state();
            let Some(d) = st.drives.get(drive) else {
                return false;
            };
            let Some(target) = d.items.get(parent) else {
                return false;
            };
            if target.deleted || target.kind != Kind::Folder || id == d.root {
                return false;
            }
            // Not into itself or its own descendants.
            let mut at = Some(parent);
            while let Some(current) = at {
                if current == id {
                    return false;
                }
                at = d.items.get(current).and_then(|i| i.parent.as_deref());
            }
        }
        self.change(drive, id, |item| item.parent = Some(parent.to_owned()))
    }

    /// Replaces a file's bytes (and so its hash), as an edit made in SharePoint does: it adds
    /// a version.
    pub fn set_content(&self, drive: &str, id: &str, bytes: &[u8]) -> bool {
        let mut st = self.state();
        let Some(d) = st.drives.get_mut(drive) else {
            return false;
        };
        if !d.items.get(id).is_some_and(|i| i.kind == Kind::File) {
            return false;
        }
        d.touch(id, |item, mtime| item.replace_bytes(bytes, mtime))
    }

    /// Deletes an item, and everything under it; each is reported with the `deleted` facet.
    pub fn delete(&self, drive: &str, id: &str) -> bool {
        self.state()
            .drives
            .get_mut(drive)
            .is_some_and(|d| d.remove(id, false))
    }

    /// Marks an item as having permissions of its own (the `shared` facet, when asked for).
    ///
    /// As in Graph, a change of permissions alone touches nothing else of the item: the change
    /// list reports it only to a request that sent `Prefer: deltashowsharingchanges`, with the
    /// `@microsoft.graph.sharedChanged` annotation.
    pub fn set_own_permissions(&self, drive: &str, id: &str, own: bool) -> bool {
        let mut st = self.state();
        let Some(d) = st.drives.get_mut(drive) else {
            return false;
        };
        let next = d.seq + 1;
        match d.items.get_mut(id) {
            Some(item) if !item.deleted && id != d.root => {
                item.own_permissions = own;
                item.share_seq = next;
                d.seq = next;
                true
            }
            _ => false,
        }
    }

    /// Checks a file out to the person named (the `publication` facet), or back in with `None`.
    pub fn set_checked_out_by(&self, drive: &str, id: &str, who: Option<&str>) -> bool {
        self.change(drive, id, |item| {
            item.checked_out_by = who.map(str::to_owned)
        })
    }

    /// Marks a file as flagged by the malware scan (the `malware` facet).
    pub fn set_malware(&self, drive: &str, id: &str, flagged: bool) -> bool {
        self.change(drive, id, |item| item.malware = flagged)
    }

    /// Makes the item's own request answer 404, 403 or 423 (or, with `None`, the item).
    pub fn fail_item(&self, drive: &str, id: &str, fault: Option<ItemFault>) -> bool {
        let mut st = self.state();
        match st.drives.get_mut(drive).and_then(|d| d.items.get_mut(id)) {
            Some(item) => {
                item.fault = fault;
                true
            }
            None => false,
        }
    }

    /// Makes the item's downloads go wrong (or, with `None`, right).
    pub fn download_fault(&self, drive: &str, id: &str, fault: Option<DownloadFault>) -> bool {
        let mut st = self.state();
        match st.drives.get_mut(drive).and_then(|d| d.items.get_mut(id)) {
            Some(item) => {
                item.download_fault = fault;
                true
            }
            None => false,
        }
    }

    /// Applies `edit` to a live item, counting it as a change.
    fn change(&self, drive: &str, id: &str, edit: impl FnOnce(&mut Item)) -> bool {
        self.state()
            .drives
            .get_mut(drive)
            .is_some_and(|d| d.touch(id, |item, _| edit(item)))
    }

    // ---- writes, versions and away -----------------------------------------------------------

    /// Makes the whole fake unreachable or throttled, or (with `None`) well again.
    pub fn set_away(&self, mode: Option<AwayMode>) {
        self.state().away = mode;
    }

    /// Whether `permanentDelete` is allowed; it is, to begin with.
    pub fn set_permanent_delete(&self, allowed: bool) {
        self.state().permanent_delete = allowed;
    }

    /// Sets the bytes the rest of the site holds, which every drive's `quota.used` then counts
    /// as SharePoint's does.
    pub fn set_other_site_storage(&self, bytes: usize) {
        self.state().other_site_storage = bytes;
    }

    /// Sets a library's settings; false when there is no such drive.
    pub fn set_library_settings(&self, drive: &str, settings: FakeSettings) -> bool {
        match self.state().drives.get_mut(drive) {
            Some(d) => {
                d.settings = settings;
                true
            }
            None => false,
        }
    }

    /// The largest file a write may make; a larger one is refused 413.
    pub fn set_max_file_size(&self, bytes: u64) {
        self.state().max_file_size = Some(bytes);
    }

    /// The next write is made, and then its connection is closed without an answer.
    pub fn lose_next_answer(&self) {
        self.state().lose_next = true;
    }

    /// The next simple upload is stored as sent, but its answer carries another QuickXorHash,
    /// as when SharePoint rewrites an Office file on upload.
    pub fn rewrite_next_upload(&self) {
        self.state().rewrite_next = true;
    }

    /// Answers every content write onto an existing file with this status (for example 412),
    /// or, with `None`, as usual.
    pub fn fail_replaces(&self, status: Option<u16>) {
        self.state().replace_status = status;
    }

    /// Answers the next content writes onto an existing file with these statuses, one each, in
    /// order (412: changed meanwhile; 404: the item is deleted, then the write answered); the
    /// writes after them as usual.
    pub fn answer_next_replaces(&self, statuses: &[u16]) {
        self.state()
            .replace_answers
            .extend(statuses.iter().copied());
    }

    /// Answers every delete, to the recycle bin or for good, with this status (for example
    /// 423), or, with `None`, as usual.
    pub fn fail_deletes(&self, status: Option<u16>) {
        self.state().delete_status = status;
    }

    /// A live file's bytes.
    #[must_use]
    pub fn content(&self, drive: &str, id: &str) -> Option<Vec<u8>> {
        self.state()
            .drives
            .get(drive)?
            .items
            .get(id)
            .filter(|i| !i.deleted && i.kind == Kind::File)
            .map(|i| i.bytes.clone())
    }

    /// The id of the live item called `name` (in any case) under `parent`.
    #[must_use]
    pub fn child(&self, drive: &str, parent: &str, name: &str) -> Option<String> {
        self.state()
            .drives
            .get(drive)?
            .sibling(parent, name, "")
            .map(|i| i.id.clone())
    }

    /// A file's versions, newest first: id and size.
    #[must_use]
    pub fn versions(&self, drive: &str, id: &str) -> Vec<(String, u64)> {
        self.state()
            .drives
            .get(drive)
            .and_then(|d| d.items.get(id))
            .map(|i| {
                i.versions
                    .iter()
                    .rev()
                    .map(|(v, bytes, _)| {
                        (v.clone(), u64::try_from(bytes.len()).unwrap_or(u64::MAX))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Drops all but the newest `keep` versions of a file (at least the current one stays),
    /// as SharePoint's version limit does; false when there is no such file.
    pub fn trim_versions(&self, drive: &str, id: &str, keep: usize) -> bool {
        let mut st = self.state();
        let found = st
            .drives
            .get_mut(drive)
            .and_then(|d| d.items.get_mut(id))
            .filter(|i| !i.deleted && i.kind == Kind::File);
        match found {
            Some(item) => {
                let surplus = item.versions.len().saturating_sub(keep.max(1));
                item.versions.drain(..surplus);
                true
            }
            None => false,
        }
    }

    /// The ids of what was deleted, not permanently, in order.
    #[must_use]
    pub fn recycle_bin(&self, drive: &str) -> Vec<String> {
        self.state()
            .drives
            .get(drive)
            .map(|d| d.recycle.clone())
            .unwrap_or_default()
    }

    /// How many writes have been answered 2xx: a content upload (simple, or the last piece of
    /// a session), a new folder, a rename or move, a delete. Opening a session and a piece
    /// that is not the last change nothing and do not count.
    #[must_use]
    pub fn writes(&self) -> u64 {
        self.state().writes
    }

    /// Each write answered 2xx, in order: its method (`PUT`, `POST`, `PATCH`, `DELETE`) and the
    /// id of the item it made or touched.
    #[must_use]
    pub fn written(&self) -> Vec<(String, String)> {
        self.state().written.clone()
    }

    /// Every live item of a drive below its top folder, by its path of names (`a/b.txt`), with a
    /// file's bytes (`None` for a folder), in path order.
    #[must_use]
    pub fn tree(&self, drive: &str) -> Vec<(String, Option<Vec<u8>>)> {
        let st = self.state();
        let Some(d) = st.drives.get(drive) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in d.items.values() {
            if item.deleted || item.id == d.root {
                continue;
            }
            let mut names = vec![item.name.clone()];
            let mut parent = item.parent.as_deref();
            let mut live = true;
            while let Some(id) = parent.filter(|id| *id != d.root) {
                match d.items.get(id) {
                    Some(up) if !up.deleted => {
                        names.push(up.name.clone());
                        parent = up.parent.as_deref();
                    }
                    _ => {
                        live = false;
                        break;
                    }
                }
            }
            if !live {
                continue;
            }
            names.reverse();
            let bytes = (item.kind == Kind::File).then(|| item.bytes.clone());
            out.push((names.join("/"), bytes));
        }
        out.sort();
        out
    }

    // ---- behaviour -------------------------------------------------------------------------

    /// Answers every request `status` (429 or 503) with `Retry-After: retry_after`, for the
    /// next requests or for a time.
    pub fn throttle(&self, status: u16, retry_after: u32, spell: Spell) {
        self.state().throttle = Some(Throttle {
            status,
            retry_after,
            remaining: match spell {
                Spell::Next(n) => Remaining::Requests(n),
                Spell::For(time) => Remaining::Until(Instant::now() + time),
                Spell::After { pass, then } => Remaining::After(pass, then),
            },
        });
    }

    /// Ends a throttle at once.
    pub fn clear_throttle(&self) {
        self.state().throttle = None;
    }

    /// Makes every token issued so far stop working.
    pub fn expire_tokens(&self) {
        self.state().tokens.clear();
    }

    /// Changes the client secret the token endpoint accepts, as an expired or replaced secret
    /// does: the one ShareCraft holds is refused from then on.
    pub fn set_secret(&self, secret: &str) {
        self.state().config.secret = secret.to_owned();
    }

    /// The next delta request that carries a link answers 410 (`resyncChangesApplyDifferences`)
    /// with a `Location` to start again from the beginning. It happens once.
    pub fn force_resync(&self, drive: &str) -> bool {
        match self.state().drives.get_mut(drive) {
            Some(d) => {
                d.resync = true;
                true
            }
            None => false,
        }
    }

    /// How many items a delta page holds, from the next request on.
    pub fn set_page_size(&self, size: usize) {
        self.state().config.page_size = size.max(1);
    }

    /// How long tokens issued from now on last.
    pub fn set_token_lifetime(&self, lifetime: Duration) {
        self.state().config.token_lifetime = lifetime;
    }

    /// Makes a delta's last page repeat its first item, as Graph sometimes does.
    pub fn set_repeat_items(&self, repeat: bool) {
        self.state().repeat_items = repeat;
    }

    /// With `false`, `/_vti_bin/client.svc` answers 401 without naming the tenant, so a client
    /// has to find it through the OpenID configuration instead.
    pub fn set_realm(&self, named: bool) {
        self.state().realm = named;
    }

    /// Fills a drive with a sample library for browser checks: `files` text files in folders
    /// of twenty, a notebook, a flagged file and a folder with permissions of its own.
    pub fn add_sample_library(&self, files: usize) -> Option<String> {
        let site = self.config().site;
        let drive = self.add_drive(&site, "Documents")?;
        let root = self.root_id(&drive)?;
        let mut folder = root.clone();
        for n in 0..files {
            if n % 20 == 0 {
                folder = self.add_folder(&drive, &root, &format!("Folder {:02}", n / 20 + 1))?;
            }
            let text = format!("Sample file {} of {files}.\n", n + 1);
            self.add_file(
                &drive,
                &folder,
                &format!("file-{:04}.txt", n + 1),
                text.as_bytes(),
            )?;
        }
        self.add_package(&drive, &root, "Team notebook")?;
        let flagged = self.add_file(&drive, &root, "flagged.pdf", b"not really a pdf")?;
        self.set_malware(&drive, &flagged, true);
        let restricted = self.add_folder(&drive, &root, "Restricted")?;
        self.set_own_permissions(&drive, &restricted, true);
        self.add_file(&drive, &restricted, "private.txt", b"for a few people\n")?;
        Some(drive)
    }

    /// Stops listening and shuts every connection down.
    pub fn stop(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        for connection in self
            .shared
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            let _ = connection.shutdown(Shutdown::Both);
        }
        for acceptor in self.acceptors.drain(..) {
            let _ = acceptor.join();
        }
    }
}

impl Drop for FakeGraph {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---- the command ---------------------------------------------------------------------------

/// Runs `cargo xtask fake-graph` with `args` (everything after the command): serves a fake
/// Graph with a sample library until it is stopped, and prints the two base addresses and a
/// test client id. The test secret goes to a file, whose path is printed; the secret is not.
///
/// # Errors
/// A bad argument, a port that cannot be bound, or a secret file that cannot be written.
#[allow(dead_code)]
pub fn run(args: &[String]) -> Result<(), String> {
    let mut port = DEFAULT_PORT;
    let mut files = DEFAULT_FILES;
    let mut secret_file = std::env::temp_dir().join("sharecraft-fake-graph-secret.txt");
    let mut approve_after = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--port" => {
                port = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--port needs a port number")?;
            }
            "--files" => {
                files = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--files needs a number")?;
            }
            "--secret-file" => {
                secret_file = it.next().ok_or("--secret-file needs a path")?.into();
            }
            "--approve-after" => {
                approve_after = Some(
                    it.next()
                        .and_then(|v| v.parse::<u32>().ok())
                        .ok_or("--approve-after needs a number of polls")?,
                );
            }
            other => {
                return Err(format!(
                    "unknown argument {other}; usage: cargo xtask fake-graph --port <n> \
                     [--files <n>] [--secret-file <path>] [--approve-after <polls>]"
                ));
            }
        }
    }
    let config = Config {
        secret: random_secret(),
        ..Config::default()
    };
    write_secret(&secret_file, &config.secret)?;
    let download_port = port.checked_add(1).ok_or("--port is too high")?;
    let fake = FakeGraph::start_on(
        config.clone(),
        SocketAddr::from(([127, 0, 0, 1], port)),
        SocketAddr::from(([127, 0, 0, 1], download_port)),
    )
    .map_err(|e| format!("cannot listen on 127.0.0.1:{port} and :{download_port}: {e}"))?;
    fake.add_sample_library(files)
        .ok_or("cannot make the sample library")?;
    fake.set_approve_after(approve_after);
    println!("fake Graph and sign-in on {}", fake.graph_base());
    if let Some(polls) = approve_after {
        println!(
            "every device code is approved at poll {polls}, as a Global Administrator who \
             belongs to every site (browser checks only)"
        );
    }
    println!("fake download host on {}", fake.download_base());
    println!("tenant id {}", config.tenant_id);
    println!("test client id {}", config.client_id);
    println!("test secret in {}", secret_file.display());
    println!(
        "site https://{}/sites/{} with {files} sample files in its Documents library",
        config.host, config.site
    );
    println!(
        "SHARECRAFT_GRAPH_BASE={} SHARECRAFT_GRAPH_LOGIN={}",
        fake.graph_base(),
        fake.graph_base()
    );
    loop {
        thread::park();
    }
}

/// The test secret: 24 random bytes in hex.
#[allow(dead_code)]
fn random_secret() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut text = String::new();
    for _ in 0..3 {
        let word = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        text.push_str(&format!("{word:016x}"));
    }
    text
}

#[allow(dead_code)]
fn write_secret(path: &Path, secret: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    file.write_all(secret.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

// ---- the server ----------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Port {
    Graph,
    Download,
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>, port: Port) {
    while !shared.stopping() {
        match listener.accept() {
            Ok((stream, _)) => {
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                if let Ok(copy) = stream.try_clone() {
                    shared
                        .connections
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(copy);
                }
                let serving = Arc::clone(shared);
                thread::spawn(move || {
                    let _ = serve(stream, &serving, port);
                });
            }
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

struct Request {
    method: String,
    target: String,
    /// Names lower-cased.
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    fn path(&self) -> &str {
        self.target
            .split_once('?')
            .map_or(self.target.as_str(), |(path, _)| path)
    }

    fn query(&self) -> &str {
        self.target.split_once('?').map_or("", |(_, query)| query)
    }
}

fn read_request(stream: &TcpStream) -> std::io::Result<Option<Request>> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Ok(None);
    };
    let (method, target) = (method.to_owned(), target.to_owned());
    let mut headers = Vec::new();
    let mut head = line.len();
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        let n = reader.read_line(&mut header)?;
        head += n;
        if n == 0 || head > MAX_REQUEST {
            return Ok(None);
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            if name == "content-length" {
                length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    if length > MAX_BODY {
        return Ok(None);
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    Ok(Some(Request {
        method,
        target,
        headers,
        body,
    }))
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Sends this many body bytes of the promised length, then closes.
    cut_after: Option<usize>,
}

impl Response {
    fn new(status: u16, content_type: &str, body: Vec<u8>) -> Response {
        Response {
            status,
            headers: vec![("Content-Type".to_owned(), content_type.to_owned())],
            body,
            cut_after: None,
        }
    }

    fn json(status: u16, value: &Value) -> Response {
        Response::new(
            status,
            "application/json",
            serde_json::to_vec(value).unwrap_or_default(),
        )
    }

    /// A Graph error body: `{"error":{"code":..,"message":..}}`.
    fn error(status: u16, code: &str, message: &str) -> Response {
        Response::json(
            status,
            &json!({"error": {"code": code, "message": message}}),
        )
    }

    fn with(mut self, name: &str, value: &str) -> Response {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        410 => "Gone",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        416 => "Range Not Satisfiable",
        423 => "Locked",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn write_response(stream: &mut TcpStream, response: &Response) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        status_text(response.status),
        response.body.len()
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    let sent = response.cut_after.map_or(response.body.as_slice(), |n| {
        response.body.get(..n).unwrap_or(response.body.as_slice())
    });
    stream.write_all(sent)?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

fn serve(mut stream: TcpStream, shared: &Shared, port: Port) -> std::io::Result<()> {
    stream.set_read_timeout(Some(IDLE))?;
    let Some(request) = read_request(&stream)? else {
        return Ok(());
    };
    let (response, lost) = {
        let mut st = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.away == Some(AwayMode::Unreachable) {
            // Heard, never answered.
            st.seen.unanswered += 1;
            drop(st);
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
        let wrote = st.writes;
        let at = Instant::now();
        let response = answer(&mut st, &shared.context, &request, port);
        st.log.push(LogEntry {
            method: request.method.clone(),
            path: request.path().to_owned(),
            status: response.status,
            at,
        });
        // A write that was made but whose answer never arrives.
        let lost = st.lose_next && st.writes > wrote;
        if lost {
            st.lose_next = false;
        }
        (response, lost)
    };
    if lost {
        let _ = stream.shutdown(Shutdown::Both);
        return Ok(());
    }
    write_response(&mut stream, &response)
}

// ---- routing ---------------------------------------------------------------------------------

fn answer(st: &mut State, cx: &Context, req: &Request, port: Port) -> Response {
    if let Some(AwayMode::Throttled(seconds)) = st.away {
        st.seen.throttled += 1;
        return Response::error(503, "serviceNotAvailable", "The service is busy.")
            .with("Retry-After", &seconds.to_string());
    }
    if let Some(throttled) = throttled(st) {
        return throttled;
    }
    let path = percent_decode(req.path());
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match port {
        Port::Download => download(st, req, &segments),
        Port::Graph => match (req.method.as_str(), segments.as_slice()) {
            ("POST", [tenant, "oauth2", "v2.0", "token"]) => token_endpoint(st, req, tenant),
            ("GET", [tenant, "oauth2", "v2.0", "authorize"]) => {
                directory::authorize(st, req, tenant)
            }
            ("POST", [tenant, "oauth2", "v2.0", "devicecode"]) => {
                directory::device_code(st, cx, req, tenant)
            }
            ("GET", [domain, "v2.0", ".well-known", "openid-configuration"]) => {
                openid_configuration(st, domain)
            }
            ("GET", ["_vti_bin", "client.svc"]) => {
                let refused = Response::new(401, "text/plain", Vec::new());
                if st.realm {
                    refused.with(
                        "WWW-Authenticate",
                        &format!("Bearer realm=\"{}\"", st.config.tenant_id),
                    )
                } else {
                    refused
                }
            }
            (_, ["v1.0", rest @ ..]) => {
                let Some(kind) = authorised(st, req) else {
                    return Response::error(
                        401,
                        "InvalidAuthenticationToken",
                        "Access token is empty, invalid or expired.",
                    );
                };
                if let Some(answer) = directory::serve(st, req, rest, &kind) {
                    return answer;
                }
                match &kind {
                    TokenKind::App(app) if req.method == "GET" => graph(st, cx, req, rest, app),
                    TokenKind::App(app) => write(st, cx, req, rest, app),
                    // Drives and items are read and written by apps, not by a person's token.
                    TokenKind::Delegated(_) if req.method == "GET" => denied(),
                    TokenKind::Delegated(_) => denied(),
                }
            }
            _ => Response::error(404, "itemNotFound", "No such route."),
        },
    }
}

/// A 429 or 503 while a throttle lasts.
fn throttled(st: &mut State) -> Option<Response> {
    let throttle = st.throttle.as_mut()?;
    let active = match &mut throttle.remaining {
        Remaining::Requests(left) => {
            if *left == 0 {
                false
            } else {
                *left -= 1;
                true
            }
        }
        Remaining::Until(end) => Instant::now() < *end,
        Remaining::After(pass, left) => {
            if *pass > 0 {
                *pass -= 1;
                return None;
            }
            if *left == 0 {
                false
            } else {
                *left -= 1;
                true
            }
        }
    };
    if !active {
        st.throttle = None;
        return None;
    }
    let (status, retry_after) = (throttle.status, throttle.retry_after);
    st.seen.throttled += 1;
    Some(
        Response::error(status, "activityLimitReached", "Slow down.")
            .with("Retry-After", &retry_after.to_string()),
    )
}

/// What the request's bearer token was issued to, if it is live.
fn authorised(st: &mut State, req: &Request) -> Option<TokenKind> {
    let token = req
        .header("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))?;
    match st.tokens.get(token) {
        Some(found) if Instant::now() < found.expires => Some(found.kind.clone()),
        Some(_) => {
            st.tokens.remove(token);
            None
        }
        None => None,
    }
}

fn token_endpoint(st: &mut State, req: &Request, tenant: &str) -> Response {
    let form = parse_form(&String::from_utf8_lossy(&req.body));
    let grant = |wanted: &str| form.iter().any(|(n, v)| n == "grant_type" && v == wanted);
    let device = grant("urn:ietf:params:oauth:grant-type:device_code");
    if device || grant("authorization_code") {
        let tenant_ok = ["organizations", "common"]
            .iter()
            .any(|t| tenant.eq_ignore_ascii_case(t))
            || tenant.eq_ignore_ascii_case(&st.config.tenant_id);
        if !tenant_ok {
            return Response::json(
                400,
                &json!({
                    "error": "invalid_request",
                    "error_description": "AADSTS90002: Tenant not found in this directory.",
                }),
            );
        }
        return if device {
            directory::device_token(st, &form)
        } else {
            directory::code_token(st, &form)
        };
    }
    st.seen.token_requests += 1;
    let oauth = |status: u16, error: &str, description: &str| {
        Response::json(
            status,
            &json!({"error": error, "error_description": description}),
        )
    };
    if !tenant.eq_ignore_ascii_case(&st.config.tenant_id) {
        st.seen.token_failures += 1;
        return oauth(
            400,
            "invalid_request",
            "AADSTS90002: Tenant not found in this directory.",
        );
    }
    let field = |name: &str| {
        form.iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    if field("grant_type") != Some("client_credentials") {
        st.seen.token_failures += 1;
        return oauth(
            400,
            "unsupported_grant_type",
            "Only client credentials are served.",
        );
    }
    let client_id = field("client_id").unwrap_or_default().to_owned();
    let secret = field("client_secret").unwrap_or_default().to_owned();
    // The configured app, with the one secret `set_secret` changes; or any app the directory
    // knows, with a live secret and consent for `Sites.Selected`.
    let accepted = if client_id == st.config.client_id {
        secret == st.config.secret
    } else {
        directory::app_may_sign_in(st, &client_id, &secret)
    };
    if !accepted {
        st.seen.token_failures += 1;
        return oauth(
            401,
            "invalid_client",
            "AADSTS7000215: Invalid client secret provided.",
        );
    }
    st.counter += 1;
    let token = format!("fake-token-{}-{}", st.counter, random_hex());
    let lifetime = st.config.token_lifetime;
    st.tokens.insert(
        token.clone(),
        Token {
            expires: Instant::now() + lifetime,
            kind: TokenKind::App(client_id),
        },
    );
    let seconds = lifetime.as_secs();
    Response::json(
        200,
        &json!({
            "token_type": "Bearer",
            "expires_in": seconds,
            "ext_expires_in": seconds,
            "access_token": token,
        }),
    )
}

/// The tenant's OpenID configuration, asked for by its original domain
/// (`{name}.onmicrosoft.com`, `name` from `contoso.sharepoint.com`); 400 for any other.
fn openid_configuration(st: &State, domain: &str) -> Response {
    let name = st
        .config
        .host
        .strip_suffix(".sharepoint.com")
        .unwrap_or(&st.config.host);
    if !domain.eq_ignore_ascii_case(&format!("{name}.onmicrosoft.com")) {
        return Response::json(
            400,
            &json!({"error": "invalid_tenant", "error_description": "AADSTS90002: Tenant not found."}),
        );
    }
    let tenant = &st.config.tenant_id;
    Response::json(
        200,
        &json!({
            "issuer": format!("https://login.microsoftonline.com/{tenant}/v2.0"),
            "token_endpoint": format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"),
        }),
    )
}

/// Whether the query's `$select` names `field`.
fn selects(query: &str, field: &str) -> bool {
    names_in(query, "$select", field)
}

/// Whether the query's `$expand` names `field`.
fn expands(query: &str, field: &str) -> bool {
    names_in(query, "$expand", field)
}

fn names_in(query: &str, parameter: &str, field: &str) -> bool {
    parse_form(query)
        .iter()
        .filter(|(name, _)| name == parameter)
        .any(|(_, value)| {
            value
                .split(',')
                .any(|f| f.trim().eq_ignore_ascii_case(field))
        })
}

/// What an application (`app`, by app id) may read.
fn graph(st: &mut State, cx: &Context, req: &Request, rest: &[&str], app: &str) -> Response {
    let hierarchical = req
        .header("prefer")
        .is_some_and(|p| p.to_ascii_lowercase().contains("hierarchicalsharing"));
    match rest {
        ["sites", host, "sites", name] => site_answer(st, host, name, false, app),
        ["sites", host, "sites", name, "drives"] => site_answer(st, host, name, true, app),
        ["sites", id, "drives"] => {
            let found = st.sites.iter().position(|s| s.id.eq_ignore_ascii_case(id));
            match found {
                Some(at) => drives_of(st, at, app),
                None => Response::error(404, "itemNotFound", "No such site."),
            }
        }
        ["drives", drive] => match drive_access(st, drive, app) {
            Ok(d) => {
                let mut value = drive_json(&st.config.host, d);
                // As Graph: only when asked for with $select.
                if selects(req.query(), "sharePointIds") {
                    put(&mut value, "sharePointIds", sharepoint_ids(st, d));
                }
                // As SharePoint: the quota counts the whole site, so the live files and what
                // the rest of the site holds.
                if selects(req.query(), "quota") {
                    let used: usize = d
                        .items
                        .values()
                        .filter(|i| !i.deleted && i.kind == Kind::File)
                        .map(|i| i.bytes.len())
                        .sum::<usize>()
                        + st.other_site_storage;
                    put(&mut value, "quota", json!({ "used": used }));
                }
                Response::json(200, &value)
            }
            Err(response) => response,
        },
        ["drives", drive, "root"] => match st.drives.get(*drive).map(|d| d.root.clone()) {
            Some(root) => item_answer(st, cx, drive, &root, hierarchical, app),
            None => Response::error(404, "itemNotFound", "The drive was not found."),
        },
        ["drives", drive, "root", "delta" | "delta()"] => {
            let sharing = req
                .header("prefer")
                .is_some_and(|p| p.to_ascii_lowercase().contains("deltashowsharingchanges"));
            delta(st, cx, drive, req.query(), hierarchical, sharing, app)
        }
        ["drives", drive, "root:", names @ ..] if !names.is_empty() => {
            let found = st.drives.get(*drive).and_then(|d| {
                let mut at = d.root.clone();
                for name in names {
                    at = d
                        .items
                        .values()
                        .find(|i| {
                            !i.deleted
                                && i.parent.as_deref() == Some(at.as_str())
                                && i.name.eq_ignore_ascii_case(name)
                        })?
                        .id
                        .clone();
                }
                Some(at)
            });
            match found {
                Some(id) => item_answer(st, cx, drive, &id, hierarchical, app),
                None => Response::error(404, "itemNotFound", "The item was not found."),
            }
        }
        ["drives", drive, "items", item] => item_answer(st, cx, drive, item, hierarchical, app),
        // `items/{parent}:/{name}`: the child of a folder by its name (any case).
        ["drives", drive, "items", parent, name] if parent.ends_with(':') => {
            let found = st
                .drives
                .get(*drive)
                .and_then(|d| {
                    d.sibling(parent.trim_end_matches(':'), name.trim_end_matches(':'), "")
                })
                .map(|i| i.id.clone());
            match found {
                Some(id) => item_answer(st, cx, drive, &id, hierarchical, app),
                None => Response::error(404, "itemNotFound", "The item was not found."),
            }
        }
        ["drives", drive, "items", item, "versions"] => versions_answer(st, drive, item, app),
        ["drives", drive, "items", item, "permissions"] => permissions_answer(st, drive, item, app),
        [
            "drives",
            drive,
            "items",
            item,
            "versions",
            version,
            "content",
        ] => version_content(st, cx, drive, item, version, app),
        ["drives", drive, "list"] => list_answer(st, req, drive, app),
        ["drives", drive, "items", item, "listItem"] => list_item_answer(st, req, drive, item, app),
        ["shares", share, "driveItem"] => share_answer(st, share, hierarchical, app),
        _ => Response::error(404, "itemNotFound", "No such route."),
    }
}

/// A site by address (`host:` and `name:` as they come in a path), with or without its drives.
fn site_answer(st: &State, host: &str, name: &str, with_drives: bool, app: &str) -> Response {
    let host = host.trim_end_matches(':');
    let name = name.trim_end_matches(':');
    let at = st
        .sites
        .iter()
        .position(|s| s.name.eq_ignore_ascii_case(name));
    match at {
        Some(at) if host.eq_ignore_ascii_case(&st.config.host) => {
            if with_drives {
                drives_of(st, at, app)
            } else {
                match st.sites.get(at) {
                    Some(site) if site.grants.iter().any(|g| g.lets_in(app)) => Response::json(
                        200,
                        &json!({
                            "id": site.id,
                            "name": site.name,
                            "displayName": site.name,
                            "webUrl": format!("https://{}/sites/{}", st.config.host, site.name),
                        }),
                    ),
                    _ => denied(),
                }
            }
        }
        _ => Response::error(404, "itemNotFound", "The site was not found."),
    }
}

fn drives_of(st: &State, site_at: usize, app: &str) -> Response {
    let Some(site) = st.sites.get(site_at) else {
        return Response::error(404, "itemNotFound", "No such site.");
    };
    if !site.grants.iter().any(|g| g.lets_in(app)) {
        return denied();
    }
    let value: Vec<Value> = st
        .drives
        .values()
        .filter(|d| d.site == site.name)
        .map(|d| drive_json(&st.config.host, d))
        .collect();
    Response::json(200, &json!({ "value": value }))
}

fn denied() -> Response {
    Response::error(403, "accessDenied", "Access denied.")
}

/// Whether the application is granted on the site called `name` (a request met by a grant
/// that is still taking effect is refused).
fn site_allows(st: &State, name: &str, app: &str) -> bool {
    st.sites
        .iter()
        .any(|s| s.name == name && s.grants.iter().any(|g| g.lets_in(app)))
}

/// A drive the application may read, or the answer to give.
fn drive_access<'a>(st: &'a State, id: &str, app: &str) -> Result<&'a Drive, Response> {
    let drive = st
        .drives
        .get(id)
        .ok_or_else(|| Response::error(404, "itemNotFound", "The drive was not found."))?;
    if site_allows(st, &drive.site, app) {
        Ok(drive)
    } else {
        Err(denied())
    }
}

fn web_url(host: &str, drive: &Drive) -> String {
    format!(
        "https://{host}/sites/{}/{}",
        drive.site,
        drive.name.replace(' ', "%20")
    )
}

fn drive_json(host: &str, drive: &Drive) -> Value {
    json!({
        "id": drive.id,
        "name": drive.name,
        "driveType": "documentLibrary",
        "webUrl": web_url(host, drive),
    })
}

/// A drive's `sharePointIds`: its site's address and the two GUIDs of its site id
/// (`host,<siteId>,<webId>`).
fn sharepoint_ids(st: &State, drive: &Drive) -> Value {
    let host = &st.config.host;
    let id = st
        .sites
        .iter()
        .find(|s| s.name == drive.site)
        .map_or_else(|| site_id(host, &drive.site), |s| s.id.clone());
    let mut parts = id.split(',').skip(1);
    json!({
        "siteId": parts.next().unwrap_or_default(),
        "webId": parts.next().unwrap_or_default(),
        "siteUrl": format!("https://{host}/sites/{}", drive.site),
    })
}

/// An item's permissions, as SharePoint lists them: those it inherits name where from in
/// `inheritedFrom`; an item with permissions of its own lists them without it.
fn permissions_answer(st: &mut State, drive: &str, id: &str, app: &str) -> Response {
    let d = match drive_access(st, drive, app) {
        Ok(d) => d,
        Err(response) => return response,
    };
    let Some(item) = d.items.get(id).filter(|i| !i.deleted) else {
        return Response::error(404, "itemNotFound", "The item was not found.");
    };
    match item.fault {
        Some(ItemFault::NotFound) => {
            return Response::error(404, "itemNotFound", "The item was not found.");
        }
        Some(ItemFault::Forbidden) => return denied(),
        _ => {}
    }
    let value = if item.own_permissions || item.id == d.root {
        json!([
            { "id": "owners", "roles": ["owner"] },
            { "id": "members", "roles": ["write"] },
        ])
    } else {
        let from = json!({ "driveId": drive, "id": item.parent.clone().unwrap_or_default() });
        json!([
            { "id": "owners", "roles": ["owner"], "inheritedFrom": from },
            { "id": "members", "roles": ["write"], "inheritedFrom": from },
        ])
    };
    Response::json(200, &json!({ "value": value }))
}

fn share_answer(st: &State, share: &str, hierarchical: bool, app: &str) -> Response {
    let Some(encoded) = share.strip_prefix("u!") else {
        return Response::error(400, "invalidRequest", "Not a sharing token.");
    };
    let Some(address) = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
    else {
        return Response::error(400, "invalidRequest", "Not a sharing token.");
    };
    let address = percent_decode(address.trim().trim_end_matches('/')).to_lowercase();
    // The drive with the longest address that is the start of the one asked for.
    let found = st
        .drives
        .values()
        .filter_map(|d| {
            let base = percent_decode(&web_url(&st.config.host, d)).to_lowercase();
            (address == base || address.starts_with(&format!("{base}/"))).then_some((base, d))
        })
        .max_by_key(|(base, _)| base.len());
    let Some((base, drive)) = found else {
        return Response::error(404, "itemNotFound", "No library has that address.");
    };
    if !site_allows(st, &drive.site, app) {
        return denied();
    }
    // Walk the rest of the address down folders by name.
    let mut at = drive.root.as_str();
    let rest = address.strip_prefix(&base).unwrap_or_default();
    for name in rest.split('/').filter(|s| !s.is_empty()) {
        let child = drive.items.values().find(|i| {
            !i.deleted && i.parent.as_deref() == Some(at) && i.name.to_lowercase() == name
        });
        match child {
            Some(child) => at = child.id.as_str(),
            None => return Response::error(404, "itemNotFound", "Nothing at that address."),
        }
    }
    match drive.items.get(at) {
        Some(item) => Response::json(200, &item_json(drive, item, hierarchical)),
        None => Response::error(404, "itemNotFound", "Nothing at that address."),
    }
}

fn item_answer(
    st: &mut State,
    cx: &Context,
    drive: &str,
    id: &str,
    hierarchical: bool,
    app: &str,
) -> Response {
    let (value, downloadable) = {
        let d = match drive_access(st, drive, app) {
            Ok(d) => d,
            Err(response) => return response,
        };
        let Some(item) = d.items.get(id).filter(|i| !i.deleted) else {
            return Response::error(404, "itemNotFound", "The item was not found.");
        };
        match item.fault {
            Some(ItemFault::NotFound) => {
                return Response::error(404, "itemNotFound", "The item was not found.");
            }
            Some(ItemFault::Forbidden) => return denied(),
            Some(ItemFault::Locked) => {
                return Response::error(423, "resourceLocked", "The item is locked.");
            }
            None => {}
        }
        let mut value = item_json(d, item, hierarchical);
        // As SharePoint: an item asked for by itself is marked shared whether or not it has
        // permissions of its own (`Prefer: hierarchicalsharing` changes nothing here); only its
        // permission list tells.
        if item.id != d.root {
            put(
                &mut value,
                "shared",
                json!({ "scope": "users", "effectiveRoles": ["write"] }),
            );
        }
        // As Graph: a folder's size is the bytes of the live files anywhere under it. Only a
        // folder asked for by itself carries it here; listings leave folders at 0, as walking
        // the drive for every folder listed would slow the fake down.
        if item.kind != Kind::File {
            put(&mut value, "size", json!(bytes_under(d, &item.id)));
        }
        (value, item.kind == Kind::File && !item.malware)
    };
    let mut value = value;
    if downloadable {
        st.counter += 1;
        let opaque = format!("{:08x}{}", st.counter, random_hex());
        st.downloads
            .insert(opaque.clone(), (drive.to_owned(), id.to_owned(), None));
        put(
            &mut value,
            "@microsoft.graph.downloadUrl",
            Value::String(format!("{}/download/{opaque}", cx.download_base)),
        );
    }
    Response::json(200, &value)
}

fn delta(
    st: &mut State,
    cx: &Context,
    drive: &str,
    query: &str,
    hierarchical: bool,
    sharing: bool,
    app: &str,
) -> Response {
    if let Err(response) = drive_access(st, drive, app) {
        return response;
    }
    let params = parse_form(query);
    let param = |name: &str| {
        params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    let token = param("token");
    let skip = param("$skiptoken");
    let repeat = st.repeat_items;
    let page_size = st.config.page_size.max(1);
    let Some(d) = st.drives.get_mut(drive) else {
        return Response::error(404, "itemNotFound", "The drive was not found.");
    };
    // Where this page starts: after change `from`, up to change `upto`, `offset` items in.
    let (from, upto, offset) = match (&token, &skip) {
        (None, None) => (0, d.seq, 0),
        (Some(t), None) => match t.strip_prefix('t').and_then(|n| n.parse().ok()) {
            Some(from) => (from, d.seq, 0),
            None => return bad_link(),
        },
        (_, Some(s)) => match parse_skip(s) {
            Some(parts) => parts,
            None => return bad_link(),
        },
    };
    if (token.is_some() || skip.is_some()) && d.resync {
        d.resync = false;
        let again = format!("{}/v1.0/drives/{}/root/delta", cx.graph_base, d.id);
        return Response::error(
            410,
            "resyncChangesApplyDifferences",
            "The delta token is no longer valid; start again.",
        )
        .with("Location", &again);
    }
    // A change of permissions alone is reported only to a request that asks for it.
    let in_range = |n: u64| n > from && n <= upto;
    let mut changed: Vec<&Item> = d
        .items
        .values()
        .filter(|i| {
            (in_range(i.seq) || (sharing && in_range(i.share_seq))) && (from > 0 || !i.deleted)
        })
        .collect();
    changed.sort_by_key(|i| i.seq);
    let total = changed.len();
    let end = offset.saturating_add(page_size).min(total);
    let mut value: Vec<Value> = changed
        .iter()
        .skip(offset)
        .take(page_size)
        .map(|i| {
            let mut json = item_json(d, i, hierarchical);
            // As SharePoint: a listing from the start marks every item.
            if sharing && (from == 0 || in_range(i.share_seq)) {
                put(&mut json, "@microsoft.graph.sharedChanged", json!("True"));
            }
            json
        })
        .collect();
    let mut page = Map::new();
    page.insert(
        "@odata.context".to_owned(),
        Value::String(format!(
            "{}/v1.0/$metadata#drives('{}')/root/delta",
            cx.graph_base, d.id
        )),
    );
    if end < total {
        page.insert(
            "@odata.nextLink".to_owned(),
            Value::String(format!(
                "{}/v1.0/drives/{}/root/delta?$skiptoken=k{from}-{upto}-{end}",
                cx.graph_base, d.id
            )),
        );
    } else {
        if repeat && let Some(first) = changed.first() {
            value.push(item_json(d, first, hierarchical));
        }
        page.insert(
            "@odata.deltaLink".to_owned(),
            Value::String(format!(
                "{}/v1.0/drives/{}/root/delta?token=t{upto}",
                cx.graph_base, d.id
            )),
        );
    }
    page.insert("value".to_owned(), Value::Array(value));
    Response::json(200, &Value::Object(page))
}

fn bad_link() -> Response {
    Response::error(
        400,
        "invalidRequest",
        "The delta token is not one this fake made.",
    )
}

/// `k{from}-{upto}-{offset}`.
fn parse_skip(text: &str) -> Option<(u64, u64, usize)> {
    let mut parts = text.strip_prefix('k')?.split('-');
    let from = parts.next()?.parse().ok()?;
    let upto = parts.next()?.parse().ok()?;
    let offset = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((from, upto, offset))
}

fn download(st: &mut State, req: &Request, segments: &[&str]) -> Response {
    if let ["upload", opaque] = segments {
        if req.method != "PUT" {
            return Response::error(405, "methodNotAllowed", "Only PUT.");
        }
        let response = upload_piece(st, req, opaque);
        if matches!(response.status, 200 | 201) {
            st.writes += 1;
            if let Some(id) = answered_id(&response) {
                st.written.push(("PUT".to_owned(), id));
            }
        }
        return response;
    }
    let ["download", opaque] = segments else {
        return Response::error(404, "itemNotFound", "No such download.");
    };
    if req.method != "GET" {
        return Response::error(405, "methodNotAllowed", "Only GET.");
    }
    if req.header("authorization").is_some() {
        st.seen.download_token_faults += 1;
    }
    let key = st.downloads.get(*opaque).cloned();
    let found = key
        .as_ref()
        .and_then(|(drive, id, _)| st.drives.get_mut(drive)?.items.get_mut(id))
        .filter(|i| !i.deleted && i.kind == Kind::File);
    let Some(item) = found else {
        return Response::error(404, "itemNotFound", "The download is gone.");
    };
    // An older version of the file: its bytes as they were, with no faults.
    if let Some((_, _, Some(version))) = &key {
        let old = item
            .versions
            .iter()
            .find(|(id, _, _)| id == version)
            .map(|(_, bytes, _)| bytes.clone());
        let Some(bytes) = old else {
            return Response::error(404, "itemNotFound", "The download is gone.");
        };
        st.seen.downloads += 1;
        return Response::new(200, "application/octet-stream", bytes);
    }
    let mut body = item.bytes.clone();
    let mut cut_after = None;
    match item.download_fault {
        Some(DownloadFault::CutAfter(n)) => cut_after = Some(n),
        Some(DownloadFault::CutOnce(n)) => {
            cut_after = Some(n);
            item.download_fault = None;
        }
        Some(DownloadFault::StaleOnce) => {
            item.download_fault = None;
            return Response::error(403, "accessDenied", "The address has expired.");
        }
        Some(DownloadFault::StaleThen(then)) => {
            item.download_fault = None;
            match then {
                Then::Restricted => item.own_permissions = true,
                Then::Flagged => item.malware = true,
                Then::Deleted => item.deleted = true,
            }
            return Response::error(403, "accessDenied", "The address has expired.");
        }
        Some(DownloadFault::WrongBytes) => {
            for byte in &mut body {
                *byte ^= 0x55;
            }
        }
        None => {}
    }
    st.seen.downloads += 1;
    let mut response = Response::new(200, "application/octet-stream", body);
    response.cut_after = cut_after;
    response
}

// ---- reads that come with writes -------------------------------------------------------------------

fn item_missing() -> Response {
    Response::error(404, "itemNotFound", "The item was not found.")
}

/// A live file the application may read, or the answer to give.
fn live_file<'a>(st: &'a State, drive: &str, id: &str, app: &str) -> Result<&'a Item, Response> {
    drive_access(st, drive, app)?
        .items
        .get(id)
        .filter(|i| !i.deleted && i.kind == Kind::File)
        .ok_or_else(item_missing)
}

/// `GET .../items/{id}/versions`: newest first, with no hash.
fn versions_answer(st: &State, drive: &str, id: &str, app: &str) -> Response {
    let item = match live_file(st, drive, id, app) {
        Ok(item) => item,
        Err(response) => return response,
    };
    let value: Vec<Value> = item
        .versions
        .iter()
        .rev()
        .map(|(version, bytes, mtime)| {
            json!({
                "id": version,
                "lastModifiedDateTime": rfc3339(*mtime),
                "lastModifiedBy": { "user": { "displayName": "Fake Editor" } },
                "size": bytes.len(),
            })
        })
        .collect();
    Response::json(200, &json!({ "value": value }))
}

/// `GET .../items/{id}/versions/{version}/content`: a 302 to the download port.
fn version_content(
    st: &mut State,
    cx: &Context,
    drive: &str,
    id: &str,
    version: &str,
    app: &str,
) -> Response {
    let found = match live_file(st, drive, id, app) {
        Ok(item) => item.versions.iter().any(|(v, _, _)| v == version),
        Err(response) => return response,
    };
    if !found {
        return item_missing();
    }
    st.counter += 1;
    let opaque = format!("{:08x}{}", st.counter, random_hex());
    st.downloads.insert(
        opaque.clone(),
        (drive.to_owned(), id.to_owned(), Some(version.to_owned())),
    );
    Response::new(302, "text/plain", Vec::new()).with(
        "Location",
        &format!("{}/download/{opaque}", cx.download_base),
    )
}

/// `GET .../drives/{d}/list`: with `$expand=columns`, whether a column is required.
fn list_answer(st: &State, req: &Request, drive: &str, app: &str) -> Response {
    let d = match drive_access(st, drive, app) {
        Ok(d) => d,
        Err(response) => return response,
    };
    let mut value = json!({ "id": d.id, "name": d.name, "displayName": d.name });
    if expands(req.query(), "columns") {
        put(
            &mut value,
            "columns",
            json!([
                // Built-in columns: Name is always required, and is not the library's own.
                { "name": "FileLeafRef", "displayName": "Name", "required": true,
                  "readOnly": false, "hidden": false },
                { "name": "Title", "required": false },
                { "name": "Department", "required": d.settings.required_column },
            ]),
        );
    }
    Response::json(200, &value)
}

/// `GET .../items/{id}/listItem`: with `$expand=fields`, its moderation status.
fn list_item_answer(st: &State, req: &Request, drive: &str, id: &str, app: &str) -> Response {
    let item = match live_file(st, drive, id, app) {
        Ok(item) => item,
        Err(response) => return response,
    };
    let mut value = json!({ "id": item.id });
    if expands(req.query(), "fields") {
        put(
            &mut value,
            "fields",
            json!({ "_ModerationStatus": item.moderation }),
        );
    }
    Response::json(200, &value)
}

// ---- writes -----------------------------------------------------------------------------------------

/// What a write names: an item, or a name to make under a folder.
#[derive(Clone, Copy)]
enum At<'a> {
    Item(&'a str),
    New { parent: &'a str, name: &'a str },
}

/// What a content write turned out to be.
enum Place {
    Replace(String),
    Create { parent: String, name: String },
}

fn invalid(message: &str) -> Response {
    Response::error(400, "invalidRequest", message)
}

fn bad_name() -> Response {
    invalid("That name is not allowed.")
}

fn locked() -> Response {
    Response::error(423, "resourceLocked", "The item is checked out.")
}

fn name_taken() -> Response {
    Response::error(409, "nameAlreadyExists", "The name is already in use.")
}

fn too_large() -> Response {
    Response::error(413, "maxFileSizeExceeded", "The file is too large.")
}

fn not_taken() -> Response {
    Response::error(
        405,
        "methodNotAllowed",
        "The fake Graph does not take that method here.",
    )
}

/// Names SharePoint refuses: characters it forbids, a trailing dot or space, `.lock`,
/// `desktop.ini`, anything with `_vti_`, and no name at all.
fn forbidden_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    name.is_empty()
        || name
            .chars()
            .any(|c| "\"*:<>?/\\|".contains(c) || c.is_control())
        || name.ends_with('.')
        || name.ends_with(' ')
        || lower == ".lock"
        || lower == "desktop.ini"
        || lower.contains("_vti_")
}

/// A drive the application may write to (its site grant is `write`, `owner` or
/// `fullcontrol`), or the answer to give.
fn writable<'a>(st: &'a mut State, drive: &str, app: &str) -> Result<&'a mut Drive, Response> {
    let site = drive_access(st, drive, app)?.site.clone();
    let may = st.sites.iter().any(|s| {
        s.name == site
            && s.grants.iter().any(|g| {
                g.app_id == app && matches!(g.role.as_str(), "write" | "owner" | "fullcontrol")
            })
    });
    if !may {
        return Err(denied());
    }
    st.drives
        .get_mut(drive)
        .ok_or_else(|| Response::error(404, "itemNotFound", "The drive was not found."))
}

/// 412 when the request's `If-Match` is not the item's eTag.
fn precondition(req: &Request, item: &Item) -> Option<Response> {
    let wanted = req.header("if-match")?;
    (wanted != "*" && wanted != item.etag())
        .then(|| Response::error(412, "preconditionFailed", "The item has changed."))
}

/// Whether the query asks for a taken name to fail.
fn fails_on_taken_name(query: &str) -> bool {
    parse_form(query)
        .iter()
        .any(|(n, v)| n == "@microsoft.graph.conflictBehavior" && v == "fail")
}

/// What a content write to `at` does, or the refusal.
fn resolve(d: &Drive, at: At<'_>, fail: bool) -> Result<Place, Response> {
    match at {
        At::Item(id) => {
            let item = d
                .items
                .get(id)
                .filter(|i| !i.deleted)
                .ok_or_else(item_missing)?;
            if item.kind != Kind::File {
                return Err(invalid("Only a file takes content."));
            }
            if item.locked() {
                return Err(locked());
            }
            Ok(Place::Replace(item.id.clone()))
        }
        At::New { parent, name } => {
            let under = d
                .items
                .get(parent)
                .filter(|i| !i.deleted && i.kind == Kind::Folder)
                .ok_or_else(item_missing)?;
            if forbidden_name(name) {
                return Err(bad_name());
            }
            match d.sibling(&under.id, name, "") {
                None => Ok(Place::Create {
                    parent: under.id.clone(),
                    name: name.to_owned(),
                }),
                Some(found) if !fail && found.kind == Kind::File => {
                    if found.locked() {
                        Err(locked())
                    } else {
                        Ok(Place::Replace(found.id.clone()))
                    }
                }
                Some(_) => Err(name_taken()),
            }
        }
    }
}

/// Puts the bytes in place; the item's id and whether it is new.
fn store(d: &mut Drive, place: Place, bytes: &[u8]) -> (String, bool) {
    let moderation = if d.settings.approval { 2 } else { 0 };
    match place {
        Place::Replace(id) => {
            d.touch(&id, |item, mtime| {
                item.replace_bytes(bytes, mtime);
                item.moderation = moderation;
            });
            (id, false)
        }
        Place::Create { parent, name } => {
            let id = d.insert(&parent, &name, Kind::File, bytes);
            if let Some(item) = d.items.get_mut(&id) {
                item.moderation = moderation;
            }
            (id, true)
        }
    }
}

/// The `publication` facet of an upload's answer, as the library's settings make it.
fn publication(item: &Item, settings: FakeSettings) -> Value {
    let level = if settings.check_out || settings.required_column {
        "checkout"
    } else {
        "published"
    };
    let version = if settings.minor_versions {
        "0.1"
    } else {
        item.versions.last().map_or("1.0", |(id, _, _)| id.as_str())
    };
    json!({ "level": level, "versionId": version })
}

/// The answer to an upload: the item as it is now, 201 when it is new.
fn written(d: &Drive, id: &str, created: bool) -> Response {
    let Some(item) = d.items.get(id) else {
        return item_missing();
    };
    let mut value = item_json(d, item, false);
    put(&mut value, "publication", publication(item, d.settings));
    Response::json(if created { 201 } else { 200 }, &value)
}

fn write(st: &mut State, cx: &Context, req: &Request, rest: &[&str], app: &str) -> Response {
    let named = |parent: &str, name: &str| parent.ends_with(':') && name.ends_with(':');
    // As SharePoint: a POST that states no length, not even 0, is refused.
    if req.method == "POST"
        && req.header("content-length").is_none()
        && req.header("transfer-encoding").is_none()
    {
        return Response::new(411, "text/html", b"Length Required".to_vec());
    }
    let response = match (req.method.as_str(), rest) {
        ("PUT", ["drives", d, "items", id, "content"]) => {
            put_content(st, req, d, At::Item(id), app)
        }
        ("PUT", ["drives", d, "items", p, n, "content"]) if named(p, n) => {
            let at = At::New {
                parent: p.trim_end_matches(':'),
                name: n.trim_end_matches(':'),
            };
            put_content(st, req, d, at, app)
        }
        ("POST", ["drives", d, "items", id, "createUploadSession"]) => {
            return open_session(st, cx, req, d, At::Item(id), app);
        }
        ("POST", ["drives", d, "items", p, n, "createUploadSession"]) if named(p, n) => {
            let at = At::New {
                parent: p.trim_end_matches(':'),
                name: n.trim_end_matches(':'),
            };
            return open_session(st, cx, req, d, at, app);
        }
        ("POST", ["drives", d, "items", parent, "children"]) => new_folder(st, req, d, parent, app),
        ("PATCH", ["drives", d, "items", id]) => patch_item(st, req, d, id, app),
        ("DELETE", ["drives", d, "items", id]) => delete_item(st, d, id, true, app),
        ("POST", ["drives", d, "items", id, "permanentDelete"]) => {
            delete_item(st, d, id, false, app)
        }
        _ => not_taken(),
    };
    let mut response = response;
    if (200..300).contains(&response.status) {
        st.writes += 1;
        // A delete answers no item: its id is in the path.
        let id = match rest {
            ["drives", _, "items", id] if req.method == "DELETE" => Some((*id).to_owned()),
            ["drives", _, "items", id, "permanentDelete"] => Some((*id).to_owned()),
            _ => answered_id(&response),
        };
        if let Some(id) = id {
            st.written.push((req.method.clone(), id));
        }
        if st.rewrite_next && req.method == "PUT" {
            st.rewrite_next = false;
            if let Ok(mut value) = serde_json::from_slice::<Value>(&response.body)
                && let Some(hash) = value.pointer_mut("/file/hashes/quickXorHash")
            {
                *hash = Value::String("rewrittenByOffice0000000000=".to_owned());
                response.body = value.to_string().into_bytes();
            }
        }
    }
    response
}

/// The `id` of the item a write answered, if its answer is one.
fn answered_id(response: &Response) -> Option<String> {
    serde_json::from_slice::<Value>(&response.body)
        .ok()?
        .get("id")?
        .as_str()
        .map(str::to_owned)
}

fn put_content(st: &mut State, req: &Request, drive: &str, at: At<'_>, app: &str) -> Response {
    let max = st.max_file_size;
    if let (Some(status), At::Item(_)) = (st.replace_status, &at) {
        return Response::error(status, "generalException", "The write was refused.");
    }
    if let At::Item(id) = &at
        && let Some(status) = st.replace_answers.pop_front()
    {
        if status == 404
            && let Some(d) = st.drives.get_mut(drive)
        {
            d.remove(id, true);
            return item_missing();
        }
        return Response::error(status, "generalException", "The write was refused.");
    }
    let d = match writable(st, drive, app) {
        Ok(d) => d,
        Err(response) => return response,
    };
    let place = match resolve(d, at, fails_on_taken_name(req.query())) {
        Ok(place) => place,
        Err(response) => return response,
    };
    if let Place::Replace(id) = &place
        && let Some(item) = d.items.get(id)
        && let Some(refused) = precondition(req, item)
    {
        return refused;
    }
    if max.is_some_and(|limit| u64::try_from(req.body.len()).unwrap_or(u64::MAX) > limit) {
        return too_large();
    }
    // A simple upload takes 4 MiB at most; a larger file goes by an upload session.
    if u64::try_from(req.body.len()).unwrap_or(u64::MAX) > SIMPLE_UPLOAD_MAX {
        return Response::error(
            413,
            "requestEntityTooLarge",
            "Use an upload session for a file over 4 MiB.",
        );
    }
    let (id, created) = store(d, place, &req.body);
    written(d, &id, created)
}

fn open_session(
    st: &mut State,
    cx: &Context,
    req: &Request,
    drive: &str,
    at: At<'_>,
    app: &str,
) -> Response {
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    let fail = body
        .pointer("/item/@microsoft.graph.conflictBehavior")
        .and_then(Value::as_str)
        == Some("fail");
    let d = match writable(st, drive, app) {
        Ok(d) => d,
        Err(response) => return response,
    };
    let dest = match resolve(d, at, fail) {
        Ok(Place::Replace(id)) => Dest::Item(id),
        Ok(Place::Create { parent, name }) => Dest::New { parent, name },
        Err(response) => return response,
    };
    st.counter += 1;
    let opaque = format!("{:08x}{}", st.counter, random_hex());
    st.sessions.insert(
        opaque.clone(),
        Session {
            drive: drive.to_owned(),
            dest,
            fail,
            received: Vec::new(),
            total: None,
        },
    );
    Response::json(
        200,
        &json!({
            "uploadUrl": format!(
                "{}/upload/{opaque}?tempauth={}",
                cx.download_base,
                random_hex()
            ),
            "expirationDateTime": rfc3339(BASE_MTIME + 7 * 86_400),
        }),
    )
}

/// `bytes {first}-{last}/{total}`.
fn parse_range(text: &str) -> Option<(u64, u64, u64)> {
    let (span, total) = text.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    Some((
        first.trim().parse().ok()?,
        last.trim().parse().ok()?,
        total.trim().parse().ok()?,
    ))
}

/// `PUT /upload/{opaque}`: a piece of an upload session. Pieces take no token.
fn upload_piece(st: &mut State, req: &Request, opaque: &str) -> Response {
    if req.header("authorization").is_some() {
        st.seen.download_token_faults += 1;
    }
    let max = st.max_file_size;
    let Some(session) = st.sessions.get_mut(opaque) else {
        return Response::error(404, "itemNotFound", "The upload session is gone.");
    };
    let length = u64::try_from(req.body.len()).unwrap_or(u64::MAX);
    let Some((first, last, total)) = req.header("content-range").and_then(parse_range) else {
        return invalid("A Content-Range is needed.");
    };
    if last < first || last >= total || last - first + 1 != length {
        return invalid("The range does not fit the piece.");
    }
    if session.total.is_some_and(|known| known != total) {
        return invalid("The total changed.");
    }
    let have = u64::try_from(session.received.len()).unwrap_or(u64::MAX);
    if first != have {
        return Response::error(416, "invalidRange", "The piece is not the next one.");
    }
    if max.is_some_and(|limit| total > limit) {
        st.sessions.remove(opaque);
        return too_large();
    }
    let is_last = last + 1 == total;
    if !is_last && length % UPLOAD_MULTIPLE != 0 {
        return invalid("A piece must be a multiple of 320 KiB.");
    }
    session.total = Some(total);
    session.received.extend_from_slice(&req.body);
    if !is_last {
        return Response::json(
            202,
            &json!({
                "expirationDateTime": rfc3339(BASE_MTIME + 7 * 86_400),
                "nextExpectedRanges": [format!("{}-", last + 1)],
            }),
        );
    }
    let Some(done) = st.sessions.remove(opaque) else {
        return item_missing();
    };
    let Some(d) = st.drives.get_mut(&done.drive) else {
        return Response::error(404, "itemNotFound", "The drive was not found.");
    };
    let place = match resolve(d, done.dest.at(), done.fail) {
        Ok(place) => place,
        Err(response) => return response,
    };
    let (id, created) = store(d, place, &done.received);
    written(d, &id, created)
}

fn new_folder(st: &mut State, req: &Request, drive: &str, parent: &str, app: &str) -> Response {
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    let d = match writable(st, drive, app) {
        Ok(d) => d,
        Err(response) => return response,
    };
    let Some(under) = d
        .items
        .get(parent)
        .filter(|i| !i.deleted && i.kind == Kind::Folder)
        .map(|i| i.id.clone())
    else {
        return item_missing();
    };
    let Some(name) = body.get("name").and_then(Value::as_str) else {
        return invalid("A name is needed.");
    };
    if body.get("folder").is_none() {
        return invalid("Only folders are made here.");
    }
    if forbidden_name(name) {
        return bad_name();
    }
    if d.sibling(&under, name, "").is_some() {
        return name_taken();
    }
    let id = d.insert(&under, name, Kind::Folder, &[]);
    match d.items.get(&id) {
        Some(item) => Response::json(201, &item_json(d, item, false)),
        None => item_missing(),
    }
}

/// `PATCH .../items/{id}`: a new name, a new parent, or both. A folder moves whole.
fn patch_item(st: &mut State, req: &Request, drive: &str, id: &str, app: &str) -> Response {
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    let d = match writable(st, drive, app) {
        Ok(d) => d,
        Err(response) => return response,
    };
    let Some(item) = d.items.get(id).filter(|i| !i.deleted && i.id != d.root) else {
        return item_missing();
    };
    if item.locked() {
        return locked();
    }
    if let Some(refused) = precondition(req, item) {
        return refused;
    }
    let new_name = body.get("name").and_then(Value::as_str);
    let new_parent = body.pointer("/parentReference/id").and_then(Value::as_str);
    if new_name.is_none() && new_parent.is_none() {
        return invalid("A name or a parent is needed.");
    }
    let name = new_name.unwrap_or(&item.name).to_owned();
    let parent = new_parent
        .map(str::to_owned)
        .or_else(|| item.parent.clone())
        .unwrap_or_default();
    if forbidden_name(&name) {
        return bad_name();
    }
    let Some(target) = d
        .items
        .get(&parent)
        .filter(|i| !i.deleted && i.kind == Kind::Folder)
    else {
        return item_missing();
    };
    // Not into itself or its own descendants.
    let mut up = Some(target.id.as_str());
    while let Some(current) = up {
        if current == id {
            return invalid("A folder cannot move into itself.");
        }
        up = d.items.get(current).and_then(|i| i.parent.as_deref());
    }
    // A name that differs from the item's own only in case is not a clash.
    if d.sibling(&target.id, &name, id).is_some() {
        return name_taken();
    }
    let parent = target.id.clone();
    d.touch(id, |item, _| {
        item.name = name;
        item.parent = Some(parent);
    });
    match d.items.get(id) {
        Some(item) => Response::json(200, &item_json(d, item, false)),
        None => item_missing(),
    }
}

/// `DELETE` (to the recycle bin) and `permanentDelete` (`bin` false).
fn delete_item(st: &mut State, drive: &str, id: &str, bin: bool, app: &str) -> Response {
    let permanent_allowed = st.permanent_delete;
    if let Some(status) = st.delete_status {
        return Response::error(status, "generalException", "The delete was refused.");
    }
    let d = match writable(st, drive, app) {
        Ok(d) => d,
        Err(response) => return response,
    };
    if !bin && !permanent_allowed {
        return denied();
    }
    if id == d.root {
        return invalid("The root cannot be deleted.");
    }
    match d.items.get(id).filter(|i| !i.deleted) {
        None => return item_missing(),
        Some(item) if item.locked() => return locked(),
        Some(_) => {}
    }
    d.remove(id, bin);
    Response::new(204, "text/plain", Vec::new())
}

// ---- Graph's shapes ------------------------------------------------------------------------------

fn put(value: &mut Value, key: &str, entry: Value) {
    if let Value::Object(map) = value {
        map.insert(key.to_owned(), entry);
    }
}

/// The bytes of the live files anywhere under the folder `folder`.
fn bytes_under(drive: &Drive, folder: &str) -> usize {
    drive
        .items
        .values()
        .filter(|i| !i.deleted && i.kind == Kind::File)
        .filter(|i| {
            let mut at = i.parent.as_deref();
            while let Some(id) = at {
                if id == folder {
                    return true;
                }
                at = drive.items.get(id).and_then(|p| p.parent.as_deref());
            }
            false
        })
        .map(|i| i.bytes.len())
        .sum()
}

/// An item as Graph writes it. The `shared` facet is there only for an item with permissions
/// of its own, and only when the request sent `Prefer: hierarchicalsharing`.
fn item_json(drive: &Drive, item: &Item, hierarchical: bool) -> Value {
    let is_root = item.id == drive.root;
    let stamp = rfc3339(item.mtime);
    let mut value = json!({
        "id": item.id,
        "name": item.name,
        "size": item.bytes.len(),
        "eTag": item.etag(),
        "cTag": format!("\"c:{{{}}},{}\"", item.id, item.version),
        "createdDateTime": rfc3339(BASE_MTIME),
        "lastModifiedDateTime": stamp,
        "fileSystemInfo": { "lastModifiedDateTime": stamp },
        "lastModifiedBy": { "user": { "displayName": "Fake Editor" } },
    });
    // The item's page in the browser: the library's address and the names down to the item.
    let mut names = Vec::new();
    let mut at = Some(item);
    while let Some(current) = at.filter(|i| i.id != drive.root) {
        names.push(current.name.replace(' ', "%20"));
        at = current
            .parent
            .as_deref()
            .and_then(|parent| drive.items.get(parent));
    }
    names.reverse();
    let mut address = web_url(&drive.host, drive);
    for name in &names {
        address.push('/');
        address.push_str(name);
    }
    put(&mut value, "webUrl", Value::String(address));
    if let Some(who) = &item.checked_out_by {
        put(
            &mut value,
            "publication",
            json!({ "level": "checkout", "checkedOutBy": { "user": { "displayName": who } } }),
        );
    }
    let mut parent = json!({ "driveId": drive.id });
    if let Some(parent_id) = &item.parent {
        put(&mut parent, "id", Value::String(parent_id.clone()));
    }
    put(&mut value, "parentReference", parent);
    if item.deleted {
        put(&mut value, "deleted", json!({ "state": "deleted" }));
        return value;
    }
    match item.kind {
        Kind::File => put(
            &mut value,
            "file",
            json!({
                "mimeType": "application/octet-stream",
                "hashes": { "quickXorHash": item.hash },
            }),
        ),
        Kind::Folder => {
            let children = drive
                .items
                .values()
                .filter(|i| !i.deleted && i.parent.as_deref() == Some(item.id.as_str()))
                .count();
            put(&mut value, "folder", json!({ "childCount": children }));
        }
        Kind::Package => {
            put(&mut value, "folder", json!({ "childCount": 0 }));
            put(&mut value, "package", json!({ "type": "oneNote" }));
        }
    }
    if is_root {
        put(&mut value, "root", json!({}));
    }
    if item.malware {
        put(&mut value, "malware", json!({}));
    }
    if hierarchical && item.own_permissions && !is_root {
        put(&mut value, "shared", json!({}));
    }
    value
}

/// `host,<site guid>,<web guid>`, made from the names so it stays the same from run to run.
fn site_id(host: &str, name: &str) -> String {
    let sum = name.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    format!("{host},{sum:08x}-5a1e-4c0d-9b7f-0000000000a1,{sum:08x}-5a1e-4c0d-9b7f-0000000000b2")
}

/// `2026-01-01T00:00:00Z` from seconds since the Unix epoch.
fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

// ---- small helpers -------------------------------------------------------------------------------

/// Sixteen hex digits from the operating system's random seed of the standard hasher.
fn random_hex() -> String {
    use std::hash::{BuildHasher, Hasher};
    let word = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    format!("{word:016x}")
}

/// Undoes `%XX` escapes (bytes that are not valid UTF-8 afterwards become U+FFFD).
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let escaped = (byte == b'%')
            .then(|| bytes.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(decoded) => {
                out.push(decoded);
                at += 3;
            }
            None => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `a=b&c=d` (a query or a form body) as decoded pairs.
fn parse_form(text: &str) -> Vec<(String, String)> {
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (
                percent_decode(&name.replace('+', " ")),
                percent_decode(&value.replace('+', " ")),
            )
        })
        .collect()
}
