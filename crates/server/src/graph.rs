// Ported from DriveCraft src/graph.rs at 60d012d (MIT, ThineCraft)
//! Microsoft Graph, read-only and as an application: SharePoint document libraries.
//!
//! One [`Graph`] serves one tenant, so its pacer and its hold-off gate cover every request made
//! with that application ([`Graphs`] keeps one per tenant). Requests are paced, a 429, 503 or
//! 509 is waited out exactly as `Retry-After` says while every other request is held back too,
//! and 500, 502, 504 and network errors are retried with a doubling back-off. A wait of more
//! than a minute is not slept through: the request answers [`GraphError::Throttled`] at once.
//!
//! What never leaves this module: a token, the client secret, a download address (it is
//! pre-authenticated), a delta or next link, or any text of a Graph answer. Log lines carry
//! the method and path only, and errors are short sentences of ShareCraft's own.
//!
//! Every link followed with a token must point back at the Graph base ([`Graph::delta`]); a
//! download address is fetched without a token and only from the tenant's own SharePoint hosts
//! ([`Graph::open_download`]). The HTTP client follows no redirects and uses no proxy.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use records::{GraphItem, GraphKind, SecretId};
use reqwest::Url;
use serde_json::Value;
use uuid::Uuid;

use crate::AppState;
use crate::graph_auth::{AppTokens, read_address, retry_after, sharepoint_name};
use crate::graph_signin::SigninTiming;
use crate::pace::Pacer;
use crate::secrets::Secret;

/// How the change feed is asked for. Deletions come as items marked deleted, and sharing
/// information comes only on items that have permissions of their own, which is how ShareCraft
/// learns which parts of a library not everyone can open. A change of permissions alone does not
/// touch an item's content tags, so `deltashowsharingchanges` also asks for the items whose
/// permissions changed, each marked [`SHARED_CHANGED`].
pub const DELTA_PREFER: &str =
    "deltashowremovedasdeleted, hierarchicalsharing, deltashowsharingchanges";

/// The annotation Graph puts on a change-feed item whose permissions changed.
const SHARED_CHANGED: &str = "@microsoft.graph.sharedChanged";

/// Microsoft asks applications to identify themselves like this; identified traffic is
/// prioritised over anonymous traffic when a tenant is under load.
pub const USER_AGENT: &str = concat!("ISV|ThineCraft|ShareCraft/", env!("CARGO_PKG_VERSION"));

/// The Graph version every path starts with.
const VERSION: &str = "v1.0";
/// How long a connection may take to open.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection that goes silent this long is abandoned and retried, not waited on forever.
const READ_TIMEOUT: Duration = Duration::from_secs(120);
/// Attempts of one request before it gives up.
const MAX_ATTEMPTS: u32 = 8;
/// The first back-off is twice this; each one after doubles, up to 64 times this.
const BACKOFF_BASE: Duration = Duration::from_millis(500);
/// A wait longer than this is not slept through: the caller is told to come back.
pub const LONGEST_WAIT: Duration = Duration::from_secs(60);
/// The most a simple upload (one `PUT` of the content) may carry: 4 MiB, inclusive. A larger
/// file goes by an upload session.
pub const SIMPLE_UPLOAD_MAX: u64 = 4 * 1024 * 1024;
/// The size of the pieces of an upload session: 32 times 320 KiB (10 MiB). Every piece but the
/// last must be a multiple of 320 KiB.
pub const UPLOAD_PIECE: u64 = 32 * 320 * 1024;
/// What a drive is asked for: its description and the ids of the site it belongs to.
const DRIVE_SELECT: &str = "$select=id,name,webUrl,driveType,sharePointIds";

const BAD_BASE: &str = "The Microsoft Graph address could not be used.";
const NO_CLIENT: &str = "The HTTPS client could not be set up.";
const UNEXPECTED: &str = "SharePoint gave an answer ShareCraft could not read.";
pub(crate) const SERVER_TROUBLE: &str = "SharePoint is having trouble. Try again later.";
const REFUSED: &str = "SharePoint refused the request.";
const OUT_OF_SPACE: &str = "The SharePoint library is out of space.";
const FOREIGN_LINK: &str = "A link from SharePoint pointed at another server, so it was not used.";
const FOREIGN_DOWNLOAD: &str =
    "A download address was not on the organisation's SharePoint, so it was not used.";
const NOT_A_WEB_ADDRESS: &str = "That is not a web address.";
const NOT_HTTPS: &str = "The library address must start with https://.";
const OTHER_TENANT: &str = "That address is not on this organisation's SharePoint.";
const NO_SITE: &str = "No SharePoint site was found at that address.";
const NOT_A_LIBRARY: &str = "That address is not a document library on the site.";
const NO_SITE_IDS: &str = "The library does not say which site it belongs to.";
const DATABASE: &str = "The Microsoft 365 settings could not be read.";
const NO_UPLOAD_FILE: &str = "The file to upload could not be read.";
const NOTHING_TO_CHANGE: &str = "There is nothing to change.";
/// What `Graphs::for_tenant` says when the client secret cannot be read.
pub const NO_SECRET: &str = "The app's client secret could not be read.";

/// Why a Graph request did not give what was asked. The sentences are ShareCraft's own and
/// never carry a secret, a token, an address or a word of Graph's answer.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GraphError {
    /// The delta link is no longer good (410): the library is read again from the start.
    #[error("The library's list of changes has to be read again from the start.")]
    Resync,
    /// 409 or 412.
    #[error("The item changed in SharePoint meanwhile.")]
    Conflict,
    /// 404.
    #[error("SharePoint could not find it.")]
    NotFound,
    /// The sign-in was refused, or a 401 stayed after one renewal.
    #[error("Microsoft 365 did not accept the app's sign-in.")]
    Unauthorized,
    /// 403: the app was not granted the site.
    #[error("The app has not been given access to this in SharePoint.")]
    Forbidden,
    /// 423: locked or checked out.
    #[error("The file is locked or checked out in SharePoint.")]
    Locked,
    /// A write found the name taken (409 `nameAlreadyExists`).
    #[error("That name is already used in SharePoint.")]
    NameTaken,
    /// A write was refused for the name: SharePoint does not allow it.
    #[error("SharePoint does not allow that name.")]
    BadName,
    /// The file is larger than the library takes (413).
    #[error("The file is larger than SharePoint allows.")]
    TooLarge,
    /// The service asked for a wait this long (more than [`LONGEST_WAIT`], or after the last
    /// attempt).
    #[error("SharePoint asked ShareCraft to wait {} seconds.", retry_after.as_secs().max(1))]
    Throttled { retry_after: Duration },
    /// The service could not be reached.
    #[error("SharePoint could not be reached.")]
    Offline,
    /// Anything else, as a sentence.
    #[error("{0}")]
    Failed(&'static str),
}

/// Where Graph and the sign-in service are: Microsoft's, or a loopback test server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphBases {
    /// `https://graph.microsoft.com/`; the `v1.0` path is added to it.
    pub graph: Url,
    /// `https://login.microsoftonline.com/`.
    pub login: Url,
}

impl GraphBases {
    /// Microsoft's own addresses.
    ///
    /// # Errors
    /// `Failed` if they do not parse, which they always do.
    pub fn production() -> Result<GraphBases, GraphError> {
        let parse = |text: &str| Url::parse(text).map_err(|_| GraphError::Failed(BAD_BASE));
        Ok(GraphBases {
            graph: parse("https://graph.microsoft.com/")?,
            login: parse("https://login.microsoftonline.com/")?,
        })
    }

    /// Test bases: each must be exactly `http://127.0.0.1:<port>` (a trailing `/` allowed);
    /// `None` otherwise.
    #[must_use]
    pub fn loopback(graph: &str, login: &str) -> Option<GraphBases> {
        Some(GraphBases {
            graph: loopback_base(graph)?,
            login: loopback_base(login)?,
        })
    }

    /// Whether these are loopback test bases.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        is_loopback_base(&self.graph)
    }
}

fn loopback_base(text: &str) -> Option<Url> {
    let url = Url::parse(text.trim()).ok()?;
    (is_loopback_base(&url)
        && url.port().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn is_loopback_base(url: &Url) -> bool {
    url.scheme() == "http" && url.host_str() == Some("127.0.0.1")
}

/// `base` with `segments` added to its path, each escaped as one segment.
pub(crate) fn join(base: &Url, segments: &[&str]) -> Result<Url, GraphError> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|()| GraphError::Failed(BAD_BASE))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

/// The HTTP client for Graph, the sign-in service and downloads: the operating system's TLS
/// (D64), no redirects, no proxy, no cookies, 30-second connect and 120-second read time-outs.
///
/// # Errors
/// `Failed` when it cannot be built.
pub fn http_client() -> Result<reqwest::Client, GraphError> {
    reqwest::Client::builder()
        .tls_backend_native()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|_| GraphError::Failed(NO_CLIENT))
}

/// Counters for one client's traffic.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NetStats {
    pub requests: u64,
    pub retries: u64,
    pub throttled: u64,
    pub throttle_wait_ms: u64,
    /// The pace now allowed, in requests a second.
    pub pace: f64,
    /// How many times the pace was cut because the server asked for a wait.
    pub pace_cuts: u64,
}

/// A document library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriveInfo {
    pub id: String,
    pub name: String,
    pub web_url: String,
    pub drive_type: String,
}

/// One page of a library's changes.
#[derive(Clone, PartialEq, Eq)]
pub struct DeltaPage {
    pub items: Vec<GraphItem>,
    /// Ids of the items Graph marked as having had their permissions changed: the sync reads
    /// their permissions again.
    pub shared_changed: HashSet<String>,
    /// Where the walk goes on; never logged.
    pub next_link: Option<String>,
    /// Where the next walk starts, on the last page; never logged.
    pub delta_link: Option<String>,
}

impl fmt::Debug for DeltaPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hidden = |link: &Option<String>| link.as_ref().map(|_| "[hidden]");
        f.debug_struct("DeltaPage")
            .field("items", &self.items.len())
            .field("next_link", &hidden(&self.next_link))
            .field("delta_link", &hidden(&self.delta_link))
            .finish()
    }
}

/// Whether a request carries the app's token.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Auth {
    Token,
    /// A pre-authenticated download address: no token is sent to it.
    Download,
}

/// How a request's answer is read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// Success is 2xx; a refusal is told by its status alone.
    Read,
    /// As `Read`, but a refusal's `error.code` is read too ([`write_refusal`]).
    Write,
    /// A redirect (3xx) is an answer: its `Location` is wanted.
    Redirect,
}

/// The Graph client of one tenant.
pub struct Graph {
    client: reqwest::Client,
    bases: GraphBases,
    tokens: AppTokens,
    /// The organisation's name in its SharePoint hosts (`contoso`).
    name: String,
    /// No request is sent before this moment. Set when the server asks for a wait.
    not_before: Mutex<Instant>,
    /// Spaces requests out, and learns from the server how fast is too fast.
    pacer: Pacer,
    requests: AtomicU64,
    retries: AtomicU64,
    throttled: AtomicU64,
    throttle_wait_ms: AtomicU64,
    max_attempts: u32,
    backoff_base: Duration,
}

impl fmt::Debug for Graph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Graph")
            .field("name", &self.name)
            .field("bases", &self.bases)
            .field("tokens", &self.tokens)
            .finish_non_exhaustive()
    }
}

impl Graph {
    /// A client for the tenant whose SharePoint host is `host`, sending with `client` to
    /// `bases` and signing in with `tokens`.
    ///
    /// # Errors
    /// `Failed` when `host` is not a SharePoint host of the worldwide cloud.
    pub fn new(
        client: reqwest::Client,
        bases: GraphBases,
        host: &str,
        tokens: AppTokens,
    ) -> Result<Graph, GraphError> {
        let host = read_address(host)?;
        let now = Instant::now();
        Ok(Graph {
            client,
            bases,
            tokens,
            name: sharepoint_name(&host).to_owned(),
            not_before: Mutex::new(now),
            pacer: Pacer::new(now),
            requests: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            throttled: AtomicU64::new(0),
            throttle_wait_ms: AtomicU64::new(0),
            max_attempts: MAX_ATTEMPTS,
            backoff_base: BACKOFF_BASE,
        })
    }

    /// Whether the last request for the app's token was refused. Another front end may have
    /// renewed the client secret, so the connection's row is read again ([`Graphs::for_tenant`]).
    #[must_use]
    pub fn sign_in_refused(&self) -> bool {
        self.tokens.refused()
    }

    /// This client with `attempts` attempts per request and back-offs from `base`, so a test
    /// need not wait a minute for a request to give up.
    #[must_use]
    pub fn with_retries(mut self, attempts: u32, base: Duration) -> Self {
        self.max_attempts = attempts.max(1);
        self.backoff_base = base;
        self
    }

    /// The counters of this client's traffic.
    #[must_use]
    pub fn stats(&self) -> NetStats {
        NetStats {
            requests: self.requests.load(Ordering::Relaxed),
            retries: self.retries.load(Ordering::Relaxed),
            throttled: self.throttled.load(Ordering::Relaxed),
            throttle_wait_ms: self.throttle_wait_ms.load(Ordering::Relaxed),
            pace: self.pacer.rate(),
            pace_cuts: self.pacer.cuts(),
        }
    }

    /// A Graph address: the base, `v1.0`, then `segments`.
    fn api(&self, segments: &[&str]) -> Result<Url, GraphError> {
        let mut url = join(&self.bases.graph, &[VERSION])?;
        url.path_segments_mut()
            .map_err(|()| GraphError::Failed(BAD_BASE))?
            .extend(segments);
        Ok(url)
    }

    fn gate(&self) -> MutexGuard<'_, Instant> {
        self.not_before
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until requests may go again, or answers `Throttled` when that is more than
    /// [`LONGEST_WAIT`] away.
    async fn wait_for_gate(&self) -> Result<(), GraphError> {
        let until = *self.gate();
        let wait = until.saturating_duration_since(Instant::now());
        if wait > LONGEST_WAIT {
            return Err(GraphError::Throttled {
                retry_after: whole_seconds(wait),
            });
        }
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        Ok(())
    }

    /// Holds every request back for `delay`. Several requests in flight are often throttled
    /// together; only the time this actually adds to the wait is counted.
    fn hold_off(&self, delay: Duration) {
        let now = Instant::now();
        let Some(until) = now.checked_add(delay) else {
            return;
        };
        let mut gate = self.gate();
        let already = (*gate).max(now);
        if until > already {
            let added = u64::try_from((until - already).as_millis()).unwrap_or(u64::MAX);
            self.throttle_wait_ms.fetch_add(added, Ordering::Relaxed);
            *gate = until;
        }
    }

    /// The wait before attempt `attempt + 1`: doubling from twice the base, with jitter.
    fn backoff(&self, attempt: u32) -> Duration {
        let base = u64::try_from(self.backoff_base.as_millis()).unwrap_or(u64::MAX);
        let doubled = base.saturating_mul(1u64 << attempt.min(6));
        let jitter = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::from(d.subsec_nanos()))
            .unwrap_or(0)
            % (base / 5 * 4 + 1);
        Duration::from_millis(doubled.saturating_add(jitter))
    }

    /// Sends a request, honouring the server's throttling and retrying what is safe to retry.
    /// `make` is called once per attempt.
    async fn send(
        &self,
        auth: Auth,
        make: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, GraphError> {
        self.send_as(auth, Rule::Read, make).await
    }

    /// [`Graph::send`], reading the answer by `rule`.
    async fn send_as(
        &self,
        auth: Auth,
        rule: Rule,
        make: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, GraphError> {
        self.send_up_to(auth, rule, self.max_attempts, make).await
    }

    /// [`Graph::send_as`], giving up after `max_attempts` attempts.
    async fn send_up_to(
        &self,
        auth: Auth,
        rule: Rule,
        max_attempts: u32,
        make: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, GraphError> {
        let mut attempt = 0u32;
        let mut renewed = false;
        loop {
            self.wait_for_gate().await?;
            let slot = self.pacer.reserve(Instant::now());
            if !slot.is_zero() {
                tokio::time::sleep(slot).await;
            }
            let mut builder = make(&self.client);
            if auth == Auth::Token {
                let token = self.tokens.token(&self.client, false).await?;
                builder = builder.bearer_auth(token);
            }
            attempt += 1;
            let (client, request) = builder.build_split();
            let request = request.map_err(|_| GraphError::Failed(BAD_BASE))?;
            // What is being asked, for the log: the method and the path only, and nothing of a
            // download address, which is pre-authenticated.
            let what = match auth {
                Auth::Token => {
                    let path: String = request.url().path().chars().take(90).collect();
                    format!("{} {path}", request.method())
                }
                Auth::Download => "a download".to_owned(),
            };
            self.requests.fetch_add(1, Ordering::Relaxed);
            // A sending error is dropped: its text can carry the address.
            let Ok(response) = client.execute(request).await else {
                if attempt >= max_attempts {
                    eprintln!(
                        "sharecraft-server: Graph {what} could not be sent after {attempt} attempts"
                    );
                    return Err(GraphError::Offline);
                }
                self.retries.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(self.backoff(attempt)).await;
                continue;
            };
            let status = response.status();
            if status.is_success() || (rule == Rule::Redirect && status.is_redirection()) {
                return Ok(response);
            }
            match status.as_u16() {
                401 if auth == Auth::Token && !renewed => {
                    renewed = true;
                    self.tokens.token(&self.client, true).await?;
                }
                code @ (429 | 503 | 509) => {
                    // The server is asking for a pause. Wait as long as it says.
                    self.throttled.fetch_add(1, Ordering::Relaxed);
                    let delay =
                        retry_after(response.headers()).unwrap_or_else(|| self.backoff(attempt));
                    self.hold_off(delay);
                    if delay > LONGEST_WAIT || attempt >= max_attempts {
                        eprintln!(
                            "sharecraft-server: Graph answered {code} to {what}; asked to wait {}s",
                            delay.as_secs()
                        );
                        return Err(GraphError::Throttled { retry_after: delay });
                    }
                    eprintln!(
                        "sharecraft-server: Graph answered {code} to {what}; waiting {}s as asked",
                        delay.as_secs()
                    );
                    let _ = self.pacer.slow_down(Instant::now(), delay);
                }
                code @ (500 | 502 | 504) => {
                    if attempt >= max_attempts {
                        eprintln!(
                            "sharecraft-server: Graph answered {code} to {what} {attempt} times"
                        );
                        return Err(GraphError::Failed(SERVER_TROUBLE));
                    }
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(self.backoff(attempt)).await;
                }
                code if rule == Rule::Write => {
                    let (named, message) = refusal_of(response).await;
                    log_refusal(code, &what, named.as_deref(), message.as_deref());
                    return Err(write_refusal(code, named.as_deref()));
                }
                code if logged_refusal(code) => {
                    let (named, message) = refusal_of(response).await;
                    log_refusal(code, &what, named.as_deref(), message.as_deref());
                    return Err(error_for(code));
                }
                code => return Err(error_for(code)),
            }
        }
    }

    /// The JSON of a `GET` with the token.
    async fn get_json(&self, url: Url) -> Result<Value, GraphError> {
        let response = self.send(Auth::Token, |c| c.get(url.clone())).await?;
        read_json(response).await
    }

    /// A link from Graph (a next or delta link) is followed with the token attached, so it must
    /// point back at the same server and nowhere else.
    fn trusted_link(&self, link: &str) -> Result<Url, GraphError> {
        let url = Url::parse(link).map_err(|_| GraphError::Failed(FOREIGN_LINK))?;
        let base = &self.bases.graph;
        if url.scheme() == base.scheme()
            && url.host_str() == base.host_str()
            && url.port_or_known_default() == base.port_or_known_default()
            && url.username().is_empty()
            && url.password().is_none()
        {
            Ok(url)
        } else {
            Err(GraphError::Failed(FOREIGN_LINK))
        }
    }

    /// Whether `url` may be fetched as a download: `https` on the tenant's `{name}.sharepoint.com`
    /// or `{name}-my.sharepoint.com` (default port, no user name), or, with loopback test bases
    /// only, plain `http` on 127.0.0.1 (the fake Graph serves downloads on a port of its own).
    #[must_use]
    pub fn download_allowed(&self, url: &DownloadUrl) -> bool {
        let url = &url.0;
        if !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        if self.bases.is_loopback() && url.scheme() == "http" {
            return url.host_str() == Some("127.0.0.1");
        }
        let Some(host) = url.host_str() else {
            return false;
        };
        url.scheme() == "https"
            && url.port().is_none()
            && (host.eq_ignore_ascii_case(&format!("{}.sharepoint.com", self.name))
                || host.eq_ignore_ascii_case(&format!("{}-my.sharepoint.com", self.name)))
    }

    // ---- libraries ---------------------------------------------------------------------------

    /// The library `drive_id`.
    ///
    /// # Errors
    /// As any request; `Failed` for an answer that is not a library.
    pub async fn drive(&self, drive_id: &str) -> Result<DriveInfo, GraphError> {
        self.library(drive_id).await.map(|(info, _)| info)
    }

    /// The bytes of the files under a folder of the library (`item`, by id) or under its root
    /// (`None`), as the folder's own `size` says; `None` when Graph does not say. Nothing is
    /// listed yet when a library is first connected, so this stands for its size.
    ///
    /// # Errors
    /// As any request.
    pub async fn folder_size(
        &self,
        drive_id: &str,
        item: Option<&str>,
    ) -> Result<Option<u64>, GraphError> {
        let mut url = match item {
            Some(item) => self.api(&["drives", drive_id, "items", item])?,
            None => self.api(&["drives", drive_id, "root"])?,
        };
        url.set_query(Some("$select=id,size"));
        let value = self.get_json(url).await?;
        Ok(value.get("size").and_then(Value::as_u64))
    }

    /// The bytes the drive's quota says are used (`quota.used`); `None` when Graph does not say.
    /// For a SharePoint library this is the whole site's storage, every library with its
    /// versions and recycle bin, so it is only the last resort for a library's size.
    ///
    /// # Errors
    /// As any request.
    pub async fn drive_used(&self, drive_id: &str) -> Result<Option<u64>, GraphError> {
        let mut url = self.api(&["drives", drive_id])?;
        url.set_query(Some("$select=id,quota"));
        let value = self.get_json(url).await?;
        Ok(value.pointer("/quota/used").and_then(Value::as_u64))
    }

    /// The library and, when Graph gives it, its site key `host,siteId,webId`.
    async fn library(&self, drive_id: &str) -> Result<(DriveInfo, Option<String>), GraphError> {
        let mut url = self.api(&["drives", drive_id])?;
        url.set_query(Some(DRIVE_SELECT));
        let value = self.get_json(url).await?;
        let info = drive_info(&value).ok_or(GraphError::Failed(UNEXPECTED))?;
        Ok((info, site_key(&value)))
    }

    /// The document library behind an address copied from the browser, and its site key
    /// (`host,siteId,webId`). The address must be on this tenant's SharePoint.
    ///
    /// # Errors
    /// `Failed` for an address that is not usable, not this tenant's, or not a library (the
    /// site's libraries are not named); `Forbidden` when the site is not granted; as any
    /// request otherwise.
    pub async fn resolve_library(&self, address: &str) -> Result<(DriveInfo, String), GraphError> {
        let url = normalize_library_url(address)?;
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let checked = read_address(&host)?;
        if checked != host || sharepoint_name(&host) != self.name {
            return Err(GraphError::Failed(OTHER_TENANT));
        }

        // First try: ask Graph what the address points to. Under Sites.Selected this may be
        // refused; the site's own list of libraries is tried next.
        let share = format!(
            "u!{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(url.as_str())
        );
        match self
            .get_json(self.api(&["shares", &share, "driveItem"])?)
            .await
        {
            Ok(value) => {
                if let Some(id) = text(&value, "/parentReference/driveId") {
                    return self.library_with_site(&id).await;
                }
            }
            Err(
                e @ (GraphError::Unauthorized | GraphError::Throttled { .. } | GraphError::Offline),
            ) => {
                return Err(e);
            }
            Err(_) => {}
        }

        // Second try: list the site's libraries and match the address.
        let segments: Vec<String> = url
            .path_segments()
            .map(|s| s.filter(|p| !p.is_empty()).map(percent_decode).collect())
            .unwrap_or_default();
        let drives_url = match segments.as_slice() {
            [kind, name, ..]
                if ["sites", "teams", "personal"].contains(&kind.to_ascii_lowercase().as_str()) =>
            {
                self.api(&[
                    "sites",
                    &format!("{host}:"),
                    kind,
                    &format!("{name}:"),
                    "drives",
                ])?
            }
            _ => self.api(&["sites", &host, "drives"])?,
        };
        let listing = match self.get_json(drives_url).await {
            Ok(value) => value,
            Err(GraphError::NotFound) => return Err(GraphError::Failed(NO_SITE)),
            Err(e) => return Err(e),
        };
        let wanted = percent_decode(url.path()).to_lowercase();
        let wanted = wanted.trim_end_matches('/');
        let drives: Vec<DriveInfo> = listing
            .get("value")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(drive_info).collect())
            .unwrap_or_default();
        let mut best: Option<(usize, &DriveInfo)> = None;
        for drive in &drives {
            let Ok(drive_url) = Url::parse(&drive.web_url) else {
                continue;
            };
            let path = percent_decode(drive_url.path()).to_lowercase();
            let path = path.trim_end_matches('/');
            let matches = wanted == path || wanted.starts_with(&format!("{path}/"));
            if matches && best.is_none_or(|(length, _)| path.len() > length) {
                best = Some((path.len(), drive));
            }
        }
        match best {
            Some((_, drive)) => self.library_with_site(&drive.id).await,
            None => Err(GraphError::Failed(NOT_A_LIBRARY)),
        }
    }

    async fn library_with_site(&self, drive_id: &str) -> Result<(DriveInfo, String), GraphError> {
        match self.library(drive_id).await? {
            (info, Some(key)) => Ok((info, key)),
            (_, None) => Err(GraphError::Failed(NO_SITE_IDS)),
        }
    }

    // ---- items -------------------------------------------------------------------------------

    /// The library's top folder.
    ///
    /// # Errors
    /// As any request; `Failed` for an answer that is not an item.
    pub async fn root(&self, drive_id: &str) -> Result<GraphItem, GraphError> {
        let value = self
            .get_json(self.api(&["drives", drive_id, "root"])?)
            .await?;
        parse_item(&value).ok_or(GraphError::Failed(UNEXPECTED))
    }

    /// One page of the library's changes: from the start with no `link`, otherwise from a next
    /// or delta link Graph gave (refused unless it points back at the Graph base).
    ///
    /// # Errors
    /// `Resync` when the link is no longer good (410); `Failed` for a foreign link, before any
    /// token is asked for; as any request otherwise.
    pub async fn delta(&self, drive_id: &str, link: Option<&str>) -> Result<DeltaPage, GraphError> {
        let url = match link {
            Some(link) => self.trusted_link(link)?,
            None => self.api(&["drives", drive_id, "root", "delta"])?,
        };
        let response = self
            .send(Auth::Token, |c| {
                c.get(url.clone()).header("Prefer", DELTA_PREFER)
            })
            .await?;
        delta_page(response).await
    }

    /// A quick look at the change feed from `link`, for a fast check: one attempt, never waiting
    /// out a throttle (nor a server error, nor a pause another request set up). A pause already
    /// in force answers `Throttled` without any request; a throttled answer sets one, as any
    /// request does.
    ///
    /// # Errors
    /// As [`Graph::delta`]; `Throttled` at once instead of waiting.
    pub async fn peek_delta(&self, link: &str) -> Result<DeltaPage, GraphError> {
        let url = self.trusted_link(link)?;
        let wait = self.gate().saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            return Err(GraphError::Throttled {
                retry_after: whole_seconds(wait),
            });
        }
        let response = self
            .send_up_to(Auth::Token, Rule::Read, 1, |c| {
                c.get(url.clone()).header("Prefer", DELTA_PREFER)
            })
            .await?;
        delta_page(response).await
    }

    /// One item, and the pre-authenticated address its bytes download from (files only).
    ///
    /// # Errors
    /// As any request; `Failed` for an answer that is not an item.
    pub async fn item(
        &self,
        drive_id: &str,
        id: &str,
    ) -> Result<(GraphItem, Option<DownloadUrl>), GraphError> {
        let value = self
            .get_json(self.api(&["drives", drive_id, "items", id])?)
            .await?;
        let mut item = parse_item(&value).ok_or(GraphError::Failed(UNEXPECTED))?;
        // SharePoint marks every item asked for by itself as shared, even with
        // `Prefer: hierarchicalsharing` (only the change feed honours that), so the `shared` facet
        // says nothing here: the item's permission list tells.
        if !item.is_root {
            item.own_permissions = self.own_permissions(drive_id, &item.id).await?;
        }
        let download = value
            .get("@microsoft.graph.downloadUrl")
            .and_then(Value::as_str)
            .and_then(DownloadUrl::parse);
        Ok((item, download))
    }

    /// Where one item is: its id, name, folder and whether it is the top folder, for walking up
    /// a library. Its `own_permissions` is not read here (SharePoint's answer marks every item
    /// so): use [`Graph::item`] for anything that hides or holds by permissions.
    ///
    /// # Errors
    /// As any request; `Failed` for an answer that is not an item.
    pub async fn item_place(&self, drive_id: &str, id: &str) -> Result<GraphItem, GraphError> {
        let value = self
            .get_json(self.api(&["drives", drive_id, "items", id])?)
            .await?;
        let mut item = parse_item(&value).ok_or(GraphError::Failed(UNEXPECTED))?;
        item.own_permissions = false;
        Ok(item)
    }

    /// Whether an item has permissions of its own: any permission it does not inherit (one
    /// without `inheritedFrom`, a sharing link given to it alone among them).
    ///
    /// # Errors
    /// As any request; `Failed` for an answer that is not a permission list.
    async fn own_permissions(&self, drive_id: &str, id: &str) -> Result<bool, GraphError> {
        let url = self.api(&["drives", drive_id, "items", id, "permissions"])?;
        let value = self.get_json(url).await?;
        let list = value
            .get("value")
            .and_then(Value::as_array)
            .ok_or(GraphError::Failed(UNEXPECTED))?;
        Ok(list
            .iter()
            .any(|p| p.get("inheritedFrom").is_none_or(Value::is_null)))
    }

    /// The item at `path` (names joined by `/`, below the library's top folder).
    ///
    /// # Errors
    /// `NotFound` when nothing is there; as any request; `Failed` for an answer that is not an
    /// item.
    pub async fn item_at(&self, drive_id: &str, path: &str) -> Result<GraphItem, GraphError> {
        let mut segments = vec!["drives", drive_id, "root:"];
        segments.extend(path.split('/').filter(|name| !name.is_empty()));
        let value = self.get_json(self.api(&segments)?).await?;
        parse_item(&value).ok_or(GraphError::Failed(UNEXPECTED))
    }

    /// Starts a download from `url`, an address [`Graph::item`] gave: sent with no token, and
    /// only when [`Graph::download_allowed`] passes it. The answer's body is the file.
    ///
    /// # Errors
    /// `Failed` for an address on any other host, before anything is sent; as any request
    /// otherwise.
    pub async fn open_download(&self, url: &DownloadUrl) -> Result<Download, GraphError> {
        if !self.download_allowed(url) {
            return Err(GraphError::Failed(FOREIGN_DOWNLOAD));
        }
        self.send(Auth::Download, |c| c.get(url.0.clone()))
            .await
            .map(Download)
    }

    // ---- writes ------------------------------------------------------------------------------

    /// Writes the file `body` describes: to the item named by `target`, or as a new file (the
    /// name must be free). Up to [`SIMPLE_UPLOAD_MAX`] bytes go in one `PUT`; a larger file goes
    /// by an upload session in pieces of [`UPLOAD_PIECE`]. `if_match` is the eTag the content was
    /// based on: SharePoint refuses the write with `Conflict` when the file has changed since.
    ///
    /// The answer also says whether the QuickXorHash came back as sent
    /// ([`Written::sent_hash_matched`]; a difference is reported, not failed) and whether the
    /// library's settings leave the file unpublished ([`Written::strict`]).
    ///
    /// # Errors
    /// `NameTaken`, `BadName`, `TooLarge`, `Conflict`, `Locked`, `Forbidden`, as any request;
    /// `Failed` when the file cannot be read or SharePoint stored something else.
    pub async fn put_content(
        &self,
        drive: &str,
        target: Target<'_>,
        body: &UploadBody,
        if_match: Option<&str>,
    ) -> Result<Written, GraphError> {
        let value = if body.size <= SIMPLE_UPLOAD_MAX {
            self.simple_put(drive, target, body, if_match).await?
        } else {
            self.session_put(drive, target, body, if_match).await?
        };
        let item = parse_item(&value).ok_or(GraphError::Failed(UNEXPECTED))?;
        // SharePoint may rewrite a file on upload (Office files) or leave the hash out. The
        // write is made either way, so it is reported, never failed.
        let sent_hash_matched = item
            .quick_xor
            .as_deref()
            .map(|answered| answered == body.quick_xor);
        let strict = self.strictness(drive, &item, &value).await;
        Ok(Written {
            item,
            strict,
            sent_hash_matched,
        })
    }

    /// The address of `target` followed by `tail`: `items/{id}/{tail}`, or
    /// `items/{parent}:/{name}:/{tail}` for a name to make.
    fn target_url(&self, drive: &str, target: Target<'_>, tail: &str) -> Result<Url, GraphError> {
        match target {
            Target::Item(id) => self.api(&["drives", drive, "items", id, tail]),
            Target::New { parent, name } => self.api(&[
                "drives",
                drive,
                "items",
                &format!("{parent}:"),
                &format!("{name}:"),
                tail,
            ]),
        }
    }

    async fn simple_put(
        &self,
        drive: &str,
        target: Target<'_>,
        body: &UploadBody,
        if_match: Option<&str>,
    ) -> Result<Value, GraphError> {
        let mut url = self.target_url(drive, target, "content")?;
        if matches!(target, Target::New { .. }) {
            url.set_query(Some("@microsoft.graph.conflictBehavior=fail"));
        }
        let bytes = tokio::fs::read(&body.path)
            .await
            .map_err(|_| GraphError::Failed(NO_UPLOAD_FILE))?;
        if u64::try_from(bytes.len()).ok() != Some(body.size) {
            return Err(GraphError::Failed(NO_UPLOAD_FILE));
        }
        let response = self
            .send_as(Auth::Token, Rule::Write, |c| {
                let request = c
                    .put(url.clone())
                    .header("Content-Type", "application/octet-stream")
                    .body(bytes.clone());
                match if_match {
                    Some(tag) => request.header("If-Match", tag),
                    None => request,
                }
            })
            .await?;
        read_json(response).await
    }

    /// An upload session: opened with the token, then its pieces sent to the address it gave,
    /// which is pre-authenticated and so is checked like a download address and sent no token.
    async fn session_put(
        &self,
        drive: &str,
        target: Target<'_>,
        body: &UploadBody,
        if_match: Option<&str>,
    ) -> Result<Value, GraphError> {
        use tokio::io::AsyncReadExt as _;

        let url = self.target_url(drive, target, "createUploadSession")?;
        let behaviour = match target {
            Target::Item(_) => "replace",
            Target::New { .. } => "fail",
        };
        let payload = serde_json::json!({
            "item": { "@microsoft.graph.conflictBehavior": behaviour }
        })
        .to_string();
        let response = self
            .send_as(Auth::Token, Rule::Write, |c| {
                let request = c
                    .post(url.clone())
                    .header("Content-Type", "application/json")
                    .body(payload.clone());
                match if_match {
                    Some(tag) => request.header("If-Match", tag),
                    None => request,
                }
            })
            .await?;
        let opened = read_json(response).await?;
        let upload = text(&opened, "/uploadUrl")
            .and_then(|address| DownloadUrl::parse(&address))
            .ok_or(GraphError::Failed(UNEXPECTED))?;
        if !self.download_allowed(&upload) {
            return Err(GraphError::Failed(FOREIGN_DOWNLOAD));
        }

        let mut file = tokio::fs::File::open(&body.path)
            .await
            .map_err(|_| GraphError::Failed(NO_UPLOAD_FILE))?;
        let mut sent = 0u64;
        while sent < body.size {
            let length = UPLOAD_PIECE.min(body.size - sent);
            let mut piece = vec![0u8; usize::try_from(length).map_err(|_| GraphError::TooLarge)?];
            file.read_exact(&mut piece)
                .await
                .map_err(|_| GraphError::Failed(NO_UPLOAD_FILE))?;
            let range = format!("bytes {sent}-{}/{}", sent + length - 1, body.size);
            let response = self
                .send_as(Auth::Download, Rule::Write, |c| {
                    c.put(upload.0.clone())
                        .header("Content-Range", range.clone())
                        .header("Content-Type", "application/octet-stream")
                        .body(piece.clone())
                })
                .await?;
            sent += length;
            if sent == body.size {
                return read_json(response).await;
            }
        }
        // Only a file with no bytes gets here, and a session is never opened for one.
        Err(GraphError::Failed(UNEXPECTED))
    }

    /// Which setting of the library, if any, left a file just written unpublished.
    async fn strictness(
        &self,
        drive: &str,
        item: &GraphItem,
        answer: &Value,
    ) -> Option<StrictSetting> {
        match strict_setting_of(answer, None) {
            Some(StrictSetting::CheckOut) => {
                let named = self
                    .library_settings(drive)
                    .await
                    .is_ok_and(|settings| !settings.required_columns.is_empty());
                Some(if named {
                    StrictSetting::RequiredColumns
                } else {
                    StrictSetting::CheckOut
                })
            }
            Some(other) => Some(other),
            // Only the item's list entry tells of an approval waiting. When it cannot be read,
            // the write still stands and nothing is said of it.
            None => {
                let moderation = self.moderation_of(drive, &item.id).await.ok().flatten();
                strict_setting_of(answer, moderation)
            }
        }
    }

    /// A new folder called `name` under `parent`; the name must be free.
    ///
    /// # Errors
    /// `NameTaken`, `BadName`, `Forbidden`, as any request; `Failed` for an answer that is not
    /// an item.
    pub async fn create_folder(
        &self,
        drive: &str,
        parent: &str,
        name: &str,
    ) -> Result<GraphItem, GraphError> {
        let url = self.api(&["drives", drive, "items", parent, "children"])?;
        let payload = serde_json::json!({
            "name": name,
            "folder": {},
            "@microsoft.graph.conflictBehavior": "fail",
        })
        .to_string();
        let response = self
            .send_as(Auth::Token, Rule::Write, |c| {
                c.post(url.clone())
                    .header("Content-Type", "application/json")
                    .body(payload.clone())
            })
            .await?;
        let value = read_json(response).await?;
        parse_item(&value).ok_or(GraphError::Failed(UNEXPECTED))
    }

    /// Renames the item, moves it under `parent`, or both, in one request. `if_match` is the
    /// eTag the change was based on.
    ///
    /// # Errors
    /// `NameTaken`, `BadName`, `Conflict`, `Locked`, `NotFound`, as any request; `Failed` when
    /// neither a name nor a parent is given.
    pub async fn update_item(
        &self,
        drive: &str,
        id: &str,
        name: Option<&str>,
        parent: Option<&str>,
        if_match: Option<&str>,
    ) -> Result<GraphItem, GraphError> {
        let mut change = serde_json::Map::new();
        if let Some(name) = name {
            change.insert("name".to_owned(), Value::String(name.to_owned()));
        }
        if let Some(parent) = parent {
            change.insert(
                "parentReference".to_owned(),
                serde_json::json!({ "id": parent }),
            );
        }
        if change.is_empty() {
            return Err(GraphError::Failed(NOTHING_TO_CHANGE));
        }
        let payload = Value::Object(change).to_string();
        let url = self.api(&["drives", drive, "items", id])?;
        let response = self
            .send_as(Auth::Token, Rule::Write, |c| {
                let request = c
                    .patch(url.clone())
                    .header("Content-Type", "application/json")
                    .body(payload.clone());
                match if_match {
                    Some(tag) => request.header("If-Match", tag),
                    None => request,
                }
            })
            .await?;
        let value = read_json(response).await?;
        parse_item(&value).ok_or(GraphError::Failed(UNEXPECTED))
    }

    /// Deletes the item: into the library's recycle bin, or, with `permanent`, for good. An
    /// item that is not there is deleted already, so that is `Ok`.
    ///
    /// # Errors
    /// `Forbidden` when the app may not delete for good, `Locked`, as any request.
    pub async fn delete_item(
        &self,
        drive: &str,
        id: &str,
        permanent: bool,
    ) -> Result<(), GraphError> {
        let result = if permanent {
            let url = self.api(&["drives", drive, "items", id, "permanentDelete"])?;
            // No body, but a stated length of 0: SharePoint refuses a POST without one (411).
            self.send_as(Auth::Token, Rule::Write, |c| {
                c.post(url.clone())
                    .header(reqwest::header::CONTENT_LENGTH, "0")
                    .body(Vec::<u8>::new())
            })
            .await
        } else {
            let url = self.api(&["drives", drive, "items", id])?;
            self.send_as(Auth::Token, Rule::Write, |c| c.delete(url.clone()))
                .await
        };
        match result {
            Ok(_) | Err(GraphError::NotFound) => Ok(()),
            Err(other) => Err(other),
        }
    }

    /// The item called `name` directly under `parent`.
    ///
    /// # Errors
    /// `NotFound` when nothing is there; as any request; `Failed` for an answer that is not an
    /// item.
    pub async fn child(
        &self,
        drive: &str,
        parent: &str,
        name: &str,
    ) -> Result<GraphItem, GraphError> {
        self.child_and_writer(drive, parent, name)
            .await
            .map(|(item, _)| item)
    }

    /// [`Graph::child`], with the application (client) id that last changed the item when
    /// Graph says an application did (`lastModifiedBy.application.id`).
    ///
    /// # Errors
    /// As [`Graph::child`].
    pub async fn child_and_writer(
        &self,
        drive: &str,
        parent: &str,
        name: &str,
    ) -> Result<(GraphItem, Option<String>), GraphError> {
        let url = self.api(&["drives", drive, "items", &format!("{parent}:"), name])?;
        let value = self.get_json(url).await?;
        let item = parse_item(&value).ok_or(GraphError::Failed(UNEXPECTED))?;
        Ok((item, text(&value, "/lastModifiedBy/application/id")))
    }

    // ---- versions and settings ---------------------------------------------------------------

    /// The file's versions as SharePoint lists them, newest first.
    ///
    /// # Errors
    /// As any request; `Failed` for an answer that is not a list.
    pub async fn versions(&self, drive: &str, id: &str) -> Result<Vec<GraphVersion>, GraphError> {
        let url = self.api(&["drives", drive, "items", id, "versions"])?;
        let value = self.get_json(url).await?;
        let listed = value
            .get("value")
            .and_then(Value::as_array)
            .ok_or(GraphError::Failed(UNEXPECTED))?;
        Ok(listed
            .iter()
            .filter_map(|v| {
                Some(GraphVersion {
                    id: text(v, "/id")?,
                    modified_ns: text(v, "/lastModifiedDateTime").and_then(|s| parse_time(&s)),
                    modified_by: text(v, "/lastModifiedBy/user/displayName"),
                    size: v.get("size").and_then(Value::as_u64).unwrap_or(0),
                })
            })
            .collect())
    }

    /// Starts the download of one version's bytes. Graph answers with a redirect to a
    /// pre-authenticated address; it is read from `Location` (no redirect is followed), checked
    /// as a download address, and opened with no token.
    ///
    /// # Errors
    /// `NotFound` for a version that is gone; `Failed` for an address on any other host or an
    /// answer with none; as any request.
    pub async fn open_version(
        &self,
        drive: &str,
        id: &str,
        version: &str,
    ) -> Result<Download, GraphError> {
        let url = self.api(&["drives", drive, "items", id, "versions", version, "content"])?;
        let response = self
            .send_as(Auth::Token, Rule::Redirect, |c| c.get(url.clone()))
            .await?;
        let address = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(DownloadUrl::parse)
            .ok_or(GraphError::Failed(UNEXPECTED))?;
        self.open_download(&address).await
    }

    /// What the library's list says of its settings: the columns that must be filled in. Check
    /// out, approval and minor versions stay `None`: Graph's list answer does not carry them
    /// (to confirm against a real tenant).
    ///
    /// # Errors
    /// As any request; `Failed` for an answer that is not a list.
    pub async fn library_settings(&self, drive: &str) -> Result<LibrarySettings, GraphError> {
        let mut url = self.api(&["drives", drive, "list"])?;
        url.set_query(Some("$expand=columns"));
        let value = self.get_json(url).await?;
        if value.get("id").is_none() {
            return Err(GraphError::Failed(UNEXPECTED));
        }
        let required_columns = value
            .get("columns")
            .and_then(Value::as_array)
            .map(|columns| {
                columns
                    .iter()
                    .filter(|c| user_made_required(c))
                    .filter_map(|c| text(c, "/name"))
                    .collect()
            })
            .unwrap_or_default();
        Ok(LibrarySettings {
            required_columns,
            check_out: None,
            approval: None,
            minor_versions: None,
        })
    }

    /// The file's moderation (approval) status from its list entry: 0 approved, 1 rejected, 2
    /// pending, 3 draft. `None` when the list entry does not say.
    ///
    /// # Errors
    /// As any request.
    pub async fn moderation_of(&self, drive: &str, id: &str) -> Result<Option<i64>, GraphError> {
        let mut url = self.api(&["drives", drive, "items", id, "listItem"])?;
        url.set_query(Some("$expand=fields"));
        let value = self.get_json(url).await?;
        Ok(value
            .pointer("/fields/_ModerationStatus")
            .and_then(Value::as_i64))
    }
}

/// Where a content write goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target<'a> {
    /// The file with this id: its content is replaced.
    Item(&'a str),
    /// A new file called `name` under the folder `parent`; a taken name is refused.
    New { parent: &'a str, name: &'a str },
}

/// The bytes of a file to upload: where they are, how many, and their QuickXorHash (base64),
/// which SharePoint must answer back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadBody {
    pub path: PathBuf,
    pub size: u64,
    pub quick_xor: String,
}

/// What a content write answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    pub item: GraphItem,
    /// The library setting that left the file unpublished, if one did.
    pub strict: Option<StrictSetting>,
    /// Whether the QuickXorHash SharePoint answered is the one sent: `Some(false)` when
    /// SharePoint rewrote the file, `None` when it gave no hash. The write stands in each case.
    pub sent_hash_matched: Option<bool>,
}

/// A library setting that makes a write end up unpublished: SharePoint kept the bytes, but
/// other people do not see them yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrictSetting {
    CheckOut,
    Approval,
    MinorVersions,
    RequiredColumns,
}

/// One version of a file, as SharePoint lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphVersion {
    pub id: String,
    pub modified_ns: Option<i64>,
    pub modified_by: Option<String>,
    pub size: u64,
}

/// What Graph says of a library's settings; `None` is a setting Graph cannot say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibrarySettings {
    pub required_columns: Vec<String>,
    pub check_out: Option<bool>,
    pub approval: Option<bool>,
    pub minor_versions: Option<bool>,
}

/// A pre-authenticated download address. Its query is a credential, so it has no `Display` and
/// its `Debug` shows nothing of it; it reaches the network only through [`Graph::open_download`].
#[derive(Clone, PartialEq, Eq)]
pub struct DownloadUrl(Url);

impl DownloadUrl {
    /// The address in `text`, or `None` when it is not a URL.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Url::parse(text).ok().map(Self)
    }

    /// Whether `text` shows this address: all of it, its path or its query. The address itself
    /// is never given out; this is for tests that prove it is not printed.
    #[must_use]
    pub fn appears_in(&self, text: &str) -> bool {
        text.contains(self.0.as_str())
            || text.contains(self.0.path())
            || self.0.query().is_some_and(|query| text.contains(query))
    }
}

impl std::fmt::Debug for DownloadUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DownloadUrl([hidden])")
    }
}

/// A started download. Its `Debug` hides the address a `reqwest::Response` would print.
pub struct Download(reqwest::Response);

impl Download {
    /// The advertised length of the body, when there is one.
    #[must_use]
    pub fn content_length(&self) -> Option<u64> {
        self.0.content_length()
    }

    /// The next piece of the body, or `None` at its end.
    ///
    /// # Errors
    /// `Offline` when the connection fails part-way.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, GraphError> {
        let chunk = self.0.chunk().await.map_err(|_| GraphError::Offline)?;
        Ok(chunk.map(|piece| piece.to_vec()))
    }

    /// The whole body.
    ///
    /// # Errors
    /// `Offline` when the connection fails part-way.
    pub async fn bytes(self) -> Result<Vec<u8>, GraphError> {
        let bytes = self.0.bytes().await.map_err(|_| GraphError::Offline)?;
        Ok(bytes.to_vec())
    }
}

impl std::fmt::Debug for Download {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Download({})", self.0.status().as_u16())
    }
}

/// `wait` rounded up to whole seconds.
fn whole_seconds(wait: Duration) -> Duration {
    Duration::from_secs(wait.as_secs() + u64::from(wait.subsec_nanos() > 0))
}

/// The change-feed page an answer holds.
async fn delta_page(response: reqwest::Response) -> Result<DeltaPage, GraphError> {
    let value = read_json(response).await?;
    let raw: &[Value] = value
        .get("value")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let items: Vec<GraphItem> = raw.iter().filter_map(parse_item).collect();
    let shared_changed = raw
        .iter()
        .filter(|v| match v.get(SHARED_CHANGED) {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(word)) => word.eq_ignore_ascii_case("true"),
            _ => false,
        })
        .filter_map(|v| text(v, "/id"))
        .collect();
    Ok(DeltaPage {
        items,
        shared_changed,
        next_link: text(&value, "/@odata.nextLink"),
        delta_link: text(&value, "/@odata.deltaLink"),
    })
}

/// The body of a successful answer as JSON.
async fn read_json(response: reqwest::Response) -> Result<Value, GraphError> {
    let bytes = response.bytes().await.map_err(|_| GraphError::Offline)?;
    serde_json::from_slice(&bytes).map_err(|_| GraphError::Failed(UNEXPECTED))
}

/// The error for an answer's status. The answer's text is never read.
pub(crate) fn error_for(status: u16) -> GraphError {
    match status {
        410 => GraphError::Resync,
        404 => GraphError::NotFound,
        409 | 412 => GraphError::Conflict,
        401 => GraphError::Unauthorized,
        403 => GraphError::Forbidden,
        423 => GraphError::Locked,
        507 => GraphError::Failed(OUT_OF_SPACE),
        400..=499 => GraphError::Failed(REFUSED),
        _ => GraphError::Failed(SERVER_TROUBLE),
    }
}

/// The error for a refused write: its status and the `error.code` Graph named, if any. Only the
/// code is read, never logged, and nothing else of the answer's text is kept. It is the one
/// place to change after a check against a real tenant.
pub(crate) fn write_refusal(status: u16, code: Option<&str>) -> GraphError {
    match (status, code) {
        (413, _) | (_, Some("maxFileSizeExceeded")) => GraphError::TooLarge,
        (409, Some("nameAlreadyExists")) => GraphError::NameTaken,
        (400, Some("invalidRequest")) => GraphError::BadName,
        _ => error_for(status),
    }
}

/// Whether a column of the library's list is one a person made and requires: a built-in column
/// (the name, the title, a hidden or read-only one) is required in every library and says
/// nothing of the library's settings.
fn user_made_required(column: &Value) -> bool {
    const BUILT_IN: [&str; 8] = [
        "name",
        "fileleafref",
        "title",
        "linkfilename",
        "linkfilenamenomenu",
        "linktitle",
        "linktitlenomenu",
        "contenttype",
    ];
    let flag = |key: &str| column.get(key).and_then(Value::as_bool);
    let built_in = text(column, "/name")
        .is_none_or(|name| BUILT_IN.contains(&name.to_ascii_lowercase().as_str()));
    flag("required") == Some(true)
        && flag("readOnly") != Some(true)
        && flag("hidden") != Some(true)
        && flag("isDeletable") != Some(false)
        && !built_in
}

/// The most of a refusal's body that is read.
const REFUSAL_BODY_MAX: usize = 64 * 1024;

/// The `error.code` of a refusal's body, when it has one; no more than [`REFUSAL_BODY_MAX`]
/// bytes of the body are read.
async fn refusal_of(mut response: reqwest::Response) -> (Option<String>, Option<String>) {
    let mut bytes = Vec::new();
    while bytes.len() < REFUSAL_BODY_MAX {
        match response.chunk().await {
            Ok(Some(piece)) => bytes.extend_from_slice(&piece),
            _ => break,
        }
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => (text(&value, "/error/code"), text(&value, "/error/message")),
        Err(_) => (None, None),
    }
}

/// Whether a refusal with this status is written to the log: every 4xx but those a caller
/// expects in the ordinary course (a missing item, a conflict, a changed delta, a lock).
fn logged_refusal(status: u16) -> bool {
    (400..=499).contains(&status) && !matches!(status, 404 | 409 | 410 | 412 | 423)
}

/// Writes a refusal to the log: the status, what was asked (method and path) and Graph's own
/// error code and message, one line, so a refusal shown as a plain sentence can be traced.
fn log_refusal(status: u16, what: &str, code: Option<&str>, message: Option<&str>) {
    if !logged_refusal(status) {
        return;
    }
    let message: String = message
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(300)
        .collect();
    eprintln!(
        "sharecraft-server: Graph answered {status} to {what}: {} {message}",
        code.unwrap_or("(no code)")
    );
}

/// Which library setting an item just written shows: `item` is the answer to the write (its
/// `publication` facet) and `moderation` the item's moderation status, when known. A level of
/// `checkout` is [`StrictSetting::CheckOut`] (the caller makes it `RequiredColumns` when the
/// library names a required column), a minor part to the version is `MinorVersions`, and a
/// moderation status of 2 (pending) is `Approval`. To confirm against a real tenant.
pub(crate) fn strict_setting_of(item: &Value, moderation: Option<i64>) -> Option<StrictSetting> {
    if text(item, "/publication/level").as_deref() == Some("checkout") {
        return Some(StrictSetting::CheckOut);
    }
    let minor = text(item, "/publication/versionId")
        .and_then(|version| version.split_once('.').map(|(_, minor)| minor.to_owned()))
        .and_then(|minor| minor.parse::<u64>().ok());
    if minor.is_some_and(|minor| minor != 0) {
        return Some(StrictSetting::MinorVersions);
    }
    (moderation == Some(2)).then_some(StrictSetting::Approval)
}

/// The string at a JSON pointer.
fn text(value: &Value, pointer: &str) -> Option<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn drive_info(value: &Value) -> Option<DriveInfo> {
    Some(DriveInfo {
        id: text(value, "/id")?,
        name: text(value, "/name").unwrap_or_else(|| "Documents".to_owned()),
        web_url: text(value, "/webUrl").unwrap_or_default(),
        drive_type: text(value, "/driveType").unwrap_or_default(),
    })
}

/// The site key `host,siteId,webId` from a drive's `sharePointIds`.
fn site_key(value: &Value) -> Option<String> {
    let host = text(value, "/sharePointIds/siteUrl")
        .and_then(|s| Url::parse(&s).ok())
        .and_then(|s| s.host_str().map(str::to_owned))?;
    let site = text(value, "/sharePointIds/siteId")?;
    let web = text(value, "/sharePointIds/webId")?;
    Some(format!("{host},{site},{web}"))
}

fn parse_time(s: &str) -> Option<i64> {
    let t = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()?;
    i64::try_from(t.unix_timestamp_nanos()).ok()
}

/// Reads one driveItem from Graph's JSON; `None` without an id.
///
/// A package (a OneNote notebook) is [`GraphKind::Package`], and so is an item with no facet
/// ShareCraft knows, so both are hidden. A malware facet sets `flagged`, whatever the kind.
#[must_use]
pub fn parse_item(v: &Value) -> Option<GraphItem> {
    let id = text(v, "/id")?;
    let deleted = v.get("deleted").is_some() || v.get("@removed").is_some();
    let is_root = v.get("root").is_some();
    let kind = if v.get("package").is_some() {
        GraphKind::Package
    } else if v.get("folder").is_some() || is_root {
        GraphKind::Folder
    } else if v.get("file").is_some() || deleted {
        GraphKind::File
    } else {
        GraphKind::Package
    };
    let mtime_ns = text(v, "/fileSystemInfo/lastModifiedDateTime")
        .or_else(|| text(v, "/lastModifiedDateTime"))
        .and_then(|s| parse_time(&s));
    Some(GraphItem {
        id,
        parent_id: if is_root {
            None
        } else {
            text(v, "/parentReference/id")
        },
        name: text(v, "/name").unwrap_or_default(),
        kind,
        size: v.get("size").and_then(Value::as_u64).unwrap_or(0),
        etag: text(v, "/eTag"),
        quick_xor: text(v, "/file/hashes/quickXorHash"),
        mtime_ns,
        is_root,
        deleted,
        // With `hierarchicalsharing` asked for, Graph puts a sharing facet only on an item
        // where a permission hierarchy starts: one that does not simply take its folder's
        // permissions. The facet is there, possibly empty, even when the item is not shared
        // with anyone. The library's top folder always starts one.
        own_permissions: !is_root && v.get("shared").is_some_and(|s| !s.is_null()),
        flagged: v.get("malware").is_some_and(|m| !m.is_null()),
        checked_out_by: text(v, "/publication/checkedOutBy/user/displayName"),
        modified_by: text(v, "/lastModifiedBy/user/displayName"),
        web_url: text(v, "/webUrl"),
    })
}

// ---- addresses (ported from DriveCraft src/paths.rs) --------------------------------------------

/// Tidies a library address pasted from the browser into the library's own address: view pages
/// (`/Forms/AllItems.aspx`), query strings and sharing prefixes (`/:f:/r/`) are dropped.
///
/// # Errors
/// `Failed` for text that is not a web address, or not `https://`.
pub fn normalize_library_url(input: &str) -> Result<Url, GraphError> {
    let mut url = Url::parse(input.trim()).map_err(|_| GraphError::Failed(NOT_A_WEB_ADDRESS))?;
    if url.scheme() != "https" {
        return Err(GraphError::Failed(NOT_HTTPS));
    }
    url.set_query(None);
    url.set_fragment(None);
    let mut segments: Vec<String> = url
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).map(percent_decode).collect())
        .unwrap_or_default();
    // A sharing-style prefix: /:f:/r/sites/...
    if segments.len() >= 2
        && segments
            .first()
            .is_some_and(|s| s.len() > 1 && s.starts_with(':') && s.ends_with(':'))
    {
        segments = segments.into_iter().skip(2).collect();
    }
    if let Some(at) = segments
        .iter()
        .position(|s| s.eq_ignore_ascii_case("Forms"))
    {
        segments.truncate(at);
    }
    if segments
        .last()
        .is_some_and(|last| last.to_ascii_lowercase().ends_with(".aspx"))
    {
        segments.pop();
    }
    url.path_segments_mut()
        .map_err(|()| GraphError::Failed(NOT_A_WEB_ADDRESS))?
        .clear()
        .extend(segments.iter().map(String::as_str));
    Ok(url)
}

/// What an address says about its site: the host, and for `/sites/name`, `/teams/name` and
/// `/personal/name` paths the kind and the name. `None` for an address that is not usable.
pub(crate) fn site_parts(address: &str) -> Option<(String, Option<(String, String)>)> {
    let url = normalize_library_url(address).ok()?;
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let segments: Vec<String> = url
        .path_segments()
        .map(|s| {
            s.filter(|p| !p.is_empty())
                .map(percent_decode)
                .take(2)
                .collect()
        })
        .unwrap_or_default();
    let named = match segments.as_slice() {
        [kind, name]
            if ["sites", "teams", "personal"].contains(&kind.to_ascii_lowercase().as_str()) =>
        {
            Some((kind.clone(), name.clone()))
        }
        _ => None,
    };
    Some((host, named))
}

/// The site as Graph names it from an address: `host:/sites/name`, as far as the address says.
/// Empty for an address that is not usable.
pub(crate) fn site_of_address(address: &str) -> String {
    match site_parts(address) {
        Some((host, Some((kind, name)))) => format!("{host}:/{kind}/{name}"),
        Some((host, None)) => host,
        None => String::new(),
    }
}

/// Undoes `%XX` escapes (bytes that are not valid UTF-8 afterwards become U+FFFD).
#[must_use]
pub fn percent_decode(text: &str) -> String {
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

// ---- one client per tenant ----------------------------------------------------------------------

/// The context a tenant's client secret is sealed with.
#[must_use]
pub fn secret_context(tenant: Uuid) -> Vec<u8> {
    format!("graph-client-secret:{tenant}").into_bytes()
}

/// One [`Graph`] per recorded tenant, built on first use, so the pacer and the hold-off gate
/// cover every request made with that tenant's app.
pub struct Graphs {
    client: reqwest::Client,
    /// Each client with the id of the secret it signs in with.
    graphs: Mutex<HashMap<Uuid, (SecretId, Arc<Graph>)>>,
    /// Attempts and back-off base for clients built from now on, so a test need not wait a
    /// minute for a request to give up.
    retries: Mutex<Option<(u32, Duration)>>,
    /// Waits and bounds of the administrator's sign-in; a test lowers them.
    signin_timing: Mutex<SigninTiming>,
}

impl fmt::Debug for Graphs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Graphs")
            .field("tenants", &self.lock().len())
            .finish_non_exhaustive()
    }
}

impl Graphs {
    /// No clients yet, and the HTTP client they will share.
    ///
    /// # Errors
    /// `Failed` when the HTTP client cannot be built.
    pub fn new() -> Result<Graphs, GraphError> {
        Ok(Graphs {
            client: http_client()?,
            graphs: Mutex::new(HashMap::new()),
            retries: Mutex::new(None),
            signin_timing: Mutex::new(SigninTiming::default()),
        })
    }

    /// The waits and bounds a sign-in run uses now.
    #[must_use]
    pub fn signin_timing(&self) -> SigninTiming {
        self.signin_timing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Makes the sign-in runs started from now on use `timing`. For tests.
    pub fn set_signin_timing_for_tests(&self, timing: SigninTiming) {
        *self
            .signin_timing
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = timing;
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Uuid, (SecretId, Arc<Graph>)>> {
        self.graphs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The client of the recorded tenant `tenant`; on first use its client secret is read
    /// through the secret store, and the bases come from the configuration.
    ///
    /// Another front end may have renewed the secret. A client whose last request for a token
    /// was refused ([`Graph::sign_in_refused`]) is checked against the connection's row: when the
    /// row has another secret, a new client is built and kept; when it has the same one, or the
    /// row is gone, the answer is as it was (`NotFound` for a row that is gone).
    ///
    /// # Errors
    /// `NotFound` when no such tenant is recorded; `Failed` when the record or the secret
    /// cannot be read, or the host is not usable.
    pub async fn for_tenant(
        &self,
        state: &AppState,
        tenant: Uuid,
    ) -> Result<Arc<Graph>, GraphError> {
        let cached = self
            .lock()
            .get(&tenant)
            .map(|(secret, graph)| (*secret, Arc::clone(graph)));
        if let Some((_, graph)) = &cached
            && !graph.sign_in_refused()
        {
            return Ok(Arc::clone(graph));
        }
        let record = state
            .db()
            .graph_tenant(tenant)
            .await
            .map_err(|e| {
                eprintln!("sharecraft-server: database failure: {e}");
                GraphError::Failed(DATABASE)
            })?
            .ok_or(GraphError::NotFound);
        let record = match record {
            Ok(record) => record,
            Err(error) => {
                if cached.is_some() {
                    self.forget(tenant);
                }
                return Err(error);
            }
        };
        if let Some((secret, graph)) = cached
            && secret == record.secret
        {
            return Ok(graph);
        }
        self.build(state, &record).await
    }

    /// After a request made with `old` was refused: the client to try again with, when the
    /// connection's secret was changed meanwhile (`None` when there is nothing new to try).
    pub async fn rebuilt(
        &self,
        state: &AppState,
        tenant: Uuid,
        old: &Arc<Graph>,
    ) -> Option<Arc<Graph>> {
        match self.for_tenant(state, tenant).await {
            Ok(newer) if !Arc::ptr_eq(&newer, old) => Some(newer),
            _ => None,
        }
    }

    /// Runs `call` with `graph`. When it is refused as `Unauthorized` and another front end has
    /// renewed the secret, runs it once more with the rebuilt client. Answers the client that
    /// gave the answer, so later calls need not be refused again.
    ///
    /// # Errors
    /// The error of the last call.
    pub async fn with_rebuild<T, F, Fut>(
        &self,
        state: &AppState,
        tenant: Uuid,
        graph: Arc<Graph>,
        mut call: F,
    ) -> Result<(Arc<Graph>, T), GraphError>
    where
        F: FnMut(Arc<Graph>) -> Fut,
        Fut: std::future::Future<Output = Result<T, GraphError>>,
    {
        match call(Arc::clone(&graph)).await {
            Ok(found) => Ok((graph, found)),
            Err(GraphError::Unauthorized) => match self.rebuilt(state, tenant, &graph).await {
                Some(newer) => call(Arc::clone(&newer)).await.map(|found| (newer, found)),
                None => Err(GraphError::Unauthorized),
            },
            Err(other) => Err(other),
        }
    }

    /// A client for `record`, kept for the next caller.
    async fn build(
        &self,
        state: &AppState,
        record: &records::GraphTenant,
    ) -> Result<Arc<Graph>, GraphError> {
        let db = state.db();
        let tenant = record.id;
        let secret = state
            .secret_store()
            .get(db, record.secret, &secret_context(tenant))
            .await
            .map_err(|e| {
                eprintln!(
                    "sharecraft-server: the client secret of Microsoft 365 tenant {tenant} could \
                     not be read: {e}"
                );
                GraphError::Failed(NO_SECRET)
            })?
            .ok_or(GraphError::Failed(NO_SECRET))?;
        let secret = String::from_utf8(secret).map_err(|_| GraphError::Failed(NO_SECRET))?;
        let bases = match &state.config().graph_test_bases {
            Some(bases) => bases.clone(),
            None => GraphBases::production()?,
        };
        let tokens = AppTokens::new(
            &bases,
            &record.tenant_id,
            &record.client_id,
            Secret::new(secret),
        );
        let mut graph = Graph::new(self.client.clone(), bases, &record.host, tokens)?;
        let retries = *self.retries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((attempts, base)) = retries {
            graph = graph.with_retries(attempts, base);
        }
        let graph = Arc::new(graph);
        // Another caller may have built one with this secret meanwhile: the first one kept wins.
        let mut kept = self.lock();
        if let Some((secret, other)) = kept.get(&tenant)
            && *secret == record.secret
            && !other.sign_in_refused()
        {
            return Ok(Arc::clone(other));
        }
        kept.insert(tenant, (record.secret, Arc::clone(&graph)));
        Ok(graph)
    }

    /// Makes the clients built from now on give a request up after `attempts` tries, waiting
    /// from `base` between them. For tests; clients already built are not changed.
    pub fn set_retries_for_tests(&self, attempts: u32, base: Duration) {
        *self.retries.lock().unwrap_or_else(PoisonError::into_inner) = Some((attempts, base));
    }

    /// Drops the client of `tenant`, after its secret changed or it was removed; the next use
    /// builds a new one.
    pub fn forget(&self, tenant: Uuid) {
        self.lock().remove(&tenant);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_browser_addresses() {
        let u = normalize_library_url(
            "https://contoso.sharepoint.com/sites/Team/Shared%20Documents/Forms/AllItems.aspx?viewid=1",
        )
        .unwrap();
        assert_eq!(
            u.as_str(),
            "https://contoso.sharepoint.com/sites/Team/Shared%20Documents"
        );
        let u = normalize_library_url(
            "https://contoso.sharepoint.com/:f:/r/sites/Team/Shared%20Documents?csf=1",
        )
        .unwrap();
        assert_eq!(
            u.as_str(),
            "https://contoso.sharepoint.com/sites/Team/Shared%20Documents"
        );
        assert!(normalize_library_url("http://contoso.sharepoint.com/x").is_err());
        assert!(normalize_library_url("not a link").is_err());
    }

    #[test]
    fn percent_decoding_leaves_broken_escapes() {
        assert_eq!(percent_decode("Shared%20Documents"), "Shared Documents");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }

    #[test]
    fn refusals_logged_by_status() {
        for status in [400, 401, 403, 405, 413, 422] {
            assert!(logged_refusal(status), "{status}");
        }
        for status in [200, 404, 409, 410, 412, 423, 500] {
            assert!(!logged_refusal(status), "{status}");
        }
    }

    #[test]
    fn errors_by_status() {
        assert_eq!(error_for(410), GraphError::Resync);
        assert_eq!(error_for(404), GraphError::NotFound);
        assert_eq!(error_for(412), GraphError::Conflict);
        assert_eq!(error_for(403), GraphError::Forbidden);
        assert_eq!(error_for(423), GraphError::Locked);
        assert_eq!(error_for(507), GraphError::Failed(OUT_OF_SPACE));
        assert_eq!(error_for(400), GraphError::Failed(REFUSED));
    }

    #[test]
    fn write_refusals_by_code() {
        assert_eq!(
            write_refusal(409, Some("nameAlreadyExists")),
            GraphError::NameTaken
        );
        assert_eq!(
            write_refusal(400, Some("invalidRequest")),
            GraphError::BadName
        );
        assert_eq!(write_refusal(413, None), GraphError::TooLarge);
        assert_eq!(
            write_refusal(413, Some("requestEntityTooLarge")),
            GraphError::TooLarge
        );
        assert_eq!(
            write_refusal(400, Some("maxFileSizeExceeded")),
            GraphError::TooLarge
        );
        // Anything else is told by its status, as for a read.
        assert_eq!(write_refusal(409, None), GraphError::Conflict);
        assert_eq!(write_refusal(409, Some("other")), GraphError::Conflict);
        assert_eq!(
            write_refusal(412, Some("preconditionFailed")),
            GraphError::Conflict
        );
        assert_eq!(
            write_refusal(423, Some("resourceLocked")),
            GraphError::Locked
        );
        assert_eq!(
            write_refusal(403, Some("accessDenied")),
            GraphError::Forbidden
        );
        assert_eq!(write_refusal(404, None), GraphError::NotFound);
        assert_eq!(write_refusal(507, None), error_for(507));
        assert_eq!(write_refusal(400, None), error_for(400));
    }

    #[test]
    fn strict_settings_by_answer() {
        let published =
            serde_json::json!({ "publication": { "level": "published", "versionId": "3.0" } });
        assert_eq!(strict_setting_of(&published, None), None);
        assert_eq!(strict_setting_of(&published, Some(0)), None);
        assert_eq!(
            strict_setting_of(&published, Some(2)),
            Some(StrictSetting::Approval)
        );
        let out = serde_json::json!({ "publication": { "level": "checkout", "versionId": "0.1" } });
        assert_eq!(
            strict_setting_of(&out, Some(2)),
            Some(StrictSetting::CheckOut)
        );
        let minor =
            serde_json::json!({ "publication": { "level": "published", "versionId": "1.3" } });
        assert_eq!(
            strict_setting_of(&minor, None),
            Some(StrictSetting::MinorVersions)
        );
        for odd in ["", "7", "1.x", "1."] {
            let item = serde_json::json!({ "publication": { "versionId": odd } });
            assert_eq!(strict_setting_of(&item, None), None, "{odd:?}");
        }
        assert_eq!(strict_setting_of(&serde_json::json!({}), None), None);
    }

    #[test]
    fn test_bases_are_loopback_only() {
        assert!(GraphBases::loopback("http://127.0.0.1:8210", "http://127.0.0.1:8210/").is_some());
        for bad in [
            "https://127.0.0.1:8210",
            "http://localhost:8210",
            "http://127.0.0.1",
            "http://127.0.0.1:8210/v1.0",
            "http://user@127.0.0.1:8210",
            "http://10.0.0.1:8210",
            "https://graph.microsoft.com",
        ] {
            assert!(
                GraphBases::loopback(bad, "http://127.0.0.1:1").is_none(),
                "{bad}"
            );
        }
        assert!(!GraphBases::production().unwrap().is_loopback());
    }

    #[test]
    fn user_agent_names_sharecraft() {
        assert!(USER_AGENT.starts_with("ISV|ThineCraft|ShareCraft/"));
    }
}
