//! Server settings, read from the environment.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use records::Editor;

use crate::deployment::{Deployment, Front};
use crate::graph::GraphBases;
use crate::lists::migrate::{COPY_BATCH, CopyPause, RETRY_WINDOW};
use crate::secret_provider::SecretProviderSettings;

/// Address used when `SHARECRAFT_ADDR` is not set.
pub const DEFAULT_ADDR: &str = "127.0.0.1:8787";
/// Address used when `SHARECRAFT_ADDR` is not set and `SHARECRAFT_TLS` is on.
pub const DEFAULT_TLS_ADDR: &str = "0.0.0.0:443";
/// Where plain HTTP is redirected from when `SHARECRAFT_REDIRECT_ADDR` is not set and
/// `SHARECRAFT_TLS` is on.
pub const DEFAULT_REDIRECT_ADDR: &str = "0.0.0.0:80";
/// The ACME directory used when `SHARECRAFT_ACME_DIRECTORY` is not set: Let's Encrypt
/// production.
pub const LETS_ENCRYPT_DIRECTORY: &str = "https://acme-v02.api.letsencrypt.org/directory";
/// Data directory used when `SHARECRAFT_DATA` is not set.
pub const DEFAULT_DATA: &str = "./data";
/// Static file directory used when `SHARECRAFT_WEB` is not set.
pub const DEFAULT_WEB: &str = "./web";
/// Directory of installed editors used when `SHARECRAFT_EDITORS_DIR` is not set.
pub const DEFAULT_EDITORS: &str = "./editors";
/// Largest file a document may hold, in bytes, when `SHARECRAFT_MAX_FILE_BYTES` is not set:
/// 10 GiB.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// GitHub's API address, used when `SHARECRAFT_GITHUB_API` is not set.
pub const DEFAULT_GITHUB_API: &str = "https://api.github.com";

/// The application id of ThineCraft's "ShareCraft Setup" app. Filled in when ThineCraft
/// registers it; until then the sign-in buttons are hidden unless the setting names one.
pub const DEFAULT_SETUP_CLIENT_ID: Option<&str> = None;
/// Tree nodes a file-share sync creates in one Git commit and PostgreSQL transaction.
pub const DEFAULT_SOURCE_CREATE_BATCH_SIZE: usize = 200;
/// Largest safe file-share creation batch. This keeps allocations bounded and leaves the
/// records layer comfortably below PostgreSQL's 65,535 bind-parameter limit.
pub const MAX_SOURCE_CREATE_BATCH_SIZE: usize = 1_000;

/// Coerces a configured file-share creation batch to the supported inclusive range 1..=1,000.
#[must_use]
pub const fn normalize_source_create_batch_size(value: usize) -> usize {
    if value == 0 {
        1
    } else if value > MAX_SOURCE_CREATE_BATCH_SIZE {
        MAX_SOURCE_CREATE_BATCH_SIZE
    } else {
        value
    }
}

/// How the server runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Address to listen on: a loopback address in development mode, any in production mode.
    pub addr: SocketAddr,
    /// Development mode, or production mode at a public address, behind trusted proxies or
    /// with ShareCraft's own HTTPS.
    pub deployment: Deployment,
    /// Where ShareCraft's own HTTPS gets its certificate, from `SHARECRAFT_TLS`.
    pub tls: TlsSetting,
    /// Where plain HTTP is redirected to HTTPS from; `None` when `SHARECRAFT_TLS` is off or
    /// `SHARECRAFT_REDIRECT_ADDR` is.
    pub redirect_addr: Option<SocketAddr>,
    /// A PEM file of authorities trusted, besides the system's, for the ACME directory's HTTPS:
    /// `SHARECRAFT_ACME_CA`, for tests with a test authority only (refused with Let's Encrypt).
    /// `None` unless `SHARECRAFT_TLS=acme`.
    pub acme_ca: Option<PathBuf>,
    /// Where documents are stored: the library repositories, and the content store in
    /// `blobs`.
    pub data_dir: PathBuf,
    /// Static files served at `/`.
    pub web_dir: PathBuf,
    /// A checkpoint is written once no change has arrived for this long.
    pub checkpoint_idle: Duration,
    /// A checkpoint is written at the latest this long after the first unsaved change.
    pub checkpoint_max: Duration,
    /// How long a document's room stays open after its last participant leaves, so a browser
    /// that reconnects within this time resumes where it left off.
    pub room_grace: Duration,
    /// How long one write to a client's socket may take before the connection is dropped. A
    /// client that stopped reading would otherwise keep its connection task, and its place in
    /// the room, forever.
    pub write_timeout: Duration,
    /// How often the server pings an editing WebSocket, so that a quiet one is never closed as
    /// idle by the HTTPS listener (see [`crate::limits::Limits::idle`]) or a proxy in front.
    pub ws_ping_every: Duration,
    /// Editors whose documents use the live room. Empty by default, so the room is opt-in.
    pub live_editors: Vec<Editor>,
    /// How often a live client sends a heartbeat. Its place expires after three periods.
    pub live_heartbeat: Duration,
    /// How often an open library event stream sends a keep-alive line and checks again that the
    /// session may still open the library. Cloudflare closes connections idle for 100 seconds.
    pub library_keepalive: Duration,
    /// How often a watched SharePoint library's change feed is peeked at (design D144).
    pub fast_check_every: Duration,
    /// The least time between two fast checks of one tenant's libraries (D146).
    pub fast_check_tenant_gap: Duration,
    /// A live checkpoint is asked for once the log has been quiet this long after a change.
    pub live_checkpoint_quiet: Duration,
    /// ... or once the first unsaved live change is this old, whichever comes first.
    pub live_checkpoint_wait: Duration,
    /// How long a live checkpoint ticket can be used.
    pub live_ticket_lifetime: Duration,
    /// How much unsaved live work a document may hold before it warns and pauses.
    pub live_limits: LiveLimits,
    /// The PostgreSQL database holding accounts, sessions and access grants.
    pub database_url: DatabaseUrl,
    /// Where the built editors are installed, one folder per editor, served at `/editors`.
    pub editors_dir: PathBuf,
    /// The largest file, in bytes, a file document may hold.
    pub max_file_bytes: u64,
    /// How long a chunk of an upload may go without sending a byte before it is cut off,
    /// keeping what arrived; a stalled connection would otherwise hold its session for ever.
    pub upload_idle: Duration,
    /// The GitHub API address connected libraries are read from: `https://api.github.com`
    /// unless `SHARECRAFT_GITHUB_API` names another (a plain `http://` address only then, for
    /// a test server). People using ShareCraft never choose it.
    pub github_api: String,
    /// Maximum tree nodes a file-share sync creates in one batch. GitHub and HTTP tree writes
    /// do not use this setting.
    pub source_create_batch_size: usize,
    /// Lets an S3 endpoint be plain `http://127.0.0.1:<port>`. False unless a test sets it;
    /// no environment variable reads it.
    pub s3_plain_loopback: bool,
    /// The outside secret provider, when `SHARECRAFT_SECRET_PROVIDER` and
    /// `SHARECRAFT_SECRET_PROVIDER_TOKEN_FILE` set one up; secrets are sealed here when `None`.
    pub secret_provider: Option<SecretProviderSettings>,
    /// Loopback test bases for Microsoft Graph and its sign-in service, from
    /// `SHARECRAFT_GRAPH_BASE` and `SHARECRAFT_GRAPH_LOGIN` (both `http://127.0.0.1:<port>`);
    /// Microsoft's own addresses when `None`. People using ShareCraft never choose them.
    pub graph_test_bases: Option<GraphBases>,
    /// What `SHARECRAFT_GRAPH_SETUP_CLIENT_ID` says about the "ShareCraft Setup" app the sign-in
    /// buttons use: a fixed application id (in lower case), `off` (no sign-in, no setup command)
    /// or nothing (the saved setting, then [`DEFAULT_SETUP_CLIENT_ID`], decide). Not a secret.
    pub graph_setup_client: SetupClientSetting,
    /// File-share write-back (D159): the first wait before a file open in another program on
    /// the share is tried again (30 seconds); it doubles up to `share_lock_retry_max`.
    pub share_lock_retry_first: Duration,
    /// The longest wait between two tries of a file open on the share (5 minutes, D159).
    pub share_lock_retry_max: Duration,
    /// How old a temporary file ShareCraft left on a share must be before a listing removes it
    /// (30 minutes, D165).
    pub share_temp_stale: Duration,
    /// GitHub write-back (D174): a library's waiting entries are committed once nothing new has
    /// joined them for this long (20 seconds) ...
    pub github_commit_quiet: Duration,
    /// ... or once the oldest has waited this long (2 minutes) ...
    pub github_commit_oldest: Duration,
    /// ... or once this many wait (100).
    pub github_commit_max_entries: usize,
    /// The least time between two content-creating requests with one token (1 second, D183).
    pub github_pace_gap: Duration,
    /// The most content-creating requests with one token in an hour (400, D183).
    pub github_pace_hourly: u32,
    /// How often a GitHub file's open live room is committed at most (10 minutes, D178).
    pub github_room_commit_every: Duration,
    /// How many times in a row a commit is rebuilt on a moved branch head (5, D180) ...
    pub github_move_retries: u32,
    /// ... before its entries wait this long (60 seconds, D180).
    pub github_move_wait: Duration,
    /// How list column migrations run. People using ShareCraft never change it; tests do.
    pub list_migration: ListMigrationSettings,
}

/// How list column migrations copy. No environment variable reads these.
#[derive(Clone, Debug)]
pub struct ListMigrationSettings {
    /// Rows converted in one batch (`COPY_BATCH`, 2,000).
    pub copy_batch: usize,
    /// A test hook that holds the first batch after it is read, `None` in production.
    pub after_read: Option<Arc<CopyPause>>,
    /// How long one migration may be put off (a lock not to be had, a type or Git history that
    /// cannot be read) with no progress before it stops as `failed` (`RETRY_WINDOW`, 150 s).
    pub retry_window: std::time::Duration,
    /// A test clock: milliseconds added to the time the retry window is measured by. `None` in
    /// production.
    pub retry_clock: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// A test hook: the type of this list reads as unreadable, as if its Git object were missing.
    /// `None` in production.
    pub unreadable_list: Option<Arc<std::sync::Mutex<Option<uuid::Uuid>>>>,
}

impl Default for ListMigrationSettings {
    fn default() -> Self {
        Self {
            copy_batch: COPY_BATCH,
            after_read: None,
            retry_window: RETRY_WINDOW,
            retry_clock: None,
            unreadable_list: None,
        }
    }
}

impl PartialEq for ListMigrationSettings {
    fn eq(&self, other: &Self) -> bool {
        self.copy_batch == other.copy_batch
            && self.retry_window == other.retry_window
            && match (&self.retry_clock, &other.retry_clock) {
                (None, None) => true,
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                _ => false,
            }
            && match (&self.unreadable_list, &other.unreadable_list) {
                (None, None) => true,
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                _ => false,
            }
            && match (&self.after_read, &other.after_read) {
                (None, None) => true,
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                _ => false,
            }
    }
}

impl Eq for ListMigrationSettings {}

/// Whether ShareCraft serves HTTPS itself, and with which certificate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TlsSetting {
    /// HTTPS, if any, is handled by a reverse proxy or tunnel.
    #[default]
    Off,
    /// A certificate got and renewed from an ACME authority.
    Acme(AcmeSettings),
    /// A certificate chain and its key, in PEM files.
    Files { cert: PathBuf, key: PathBuf },
}

/// The settings of `SHARECRAFT_TLS=acme`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcmeSettings {
    /// Given to the authority for expiry warnings.
    pub email: Option<String>,
    /// The authority's `https://` directory address.
    pub directory: String,
}

/// The raw HTTPS settings, as read from the environment.
#[derive(Clone, Copy, Debug, Default)]
struct TlsValues<'a> {
    /// `SHARECRAFT_TLS`.
    mode: Option<&'a str>,
    /// `SHARECRAFT_ACME_EMAIL`.
    email: Option<&'a str>,
    /// `SHARECRAFT_ACME_DIRECTORY`.
    directory: Option<&'a str>,
    /// `SHARECRAFT_TLS_CERT`.
    cert: Option<&'a str>,
    /// `SHARECRAFT_TLS_KEY`.
    key: Option<&'a str>,
    /// `SHARECRAFT_REDIRECT_ADDR`.
    redirect_addr: Option<&'a str>,
    /// `SHARECRAFT_ACME_CA`.
    acme_ca: Option<&'a str>,
}

/// The extra authority file from `SHARECRAFT_ACME_CA`'s value, for `setting`: `None` when unset
/// or empty, or when the mode is not `acme` (then it is not read).
///
/// # Errors
/// `AcmeCaWithLetsEncrypt` when it is set and the ACME directory is Let's Encrypt's: the
/// variable is only for a test authority.
fn acme_ca_from(setting: &TlsSetting, value: Option<&str>) -> Result<Option<PathBuf>, ConfigError> {
    let TlsSetting::Acme(acme) = setting else {
        return Ok(None);
    };
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if is_lets_encrypt(&acme.directory) {
        return Err(ConfigError::AcmeCaWithLetsEncrypt);
    }
    Ok(Some(PathBuf::from(value)))
}

/// The host of the ACME directory address `directory`, in lower case without a final dot:
/// `None` unless it is an `https://` address with a host and no user name or password.
pub(crate) fn directory_host(directory: &str) -> Option<String> {
    let url = reqwest::Url::parse(directory).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Whether the ACME directory `directory` is Let's Encrypt's (production or staging): its host
/// is `letsencrypt.org` or under it. An address that cannot be read counts as Let's Encrypt's.
#[must_use]
pub fn is_lets_encrypt(directory: &str) -> bool {
    directory_host(directory)
        .is_none_or(|host| host == "letsencrypt.org" || host.ends_with(".letsencrypt.org"))
}

/// The HTTPS setting from the values of `SHARECRAFT_TLS` (`off` when unset or empty, `acme` or
/// `files`), `SHARECRAFT_ACME_EMAIL`, `SHARECRAFT_ACME_DIRECTORY`, `SHARECRAFT_TLS_CERT` and
/// `SHARECRAFT_TLS_KEY`. Values the mode does not use are not checked.
///
/// # Errors
/// `BadTls` for another mode, `TlsFilesMissing` for `files` without both paths,
/// `BadAcmeDirectory` for an ACME directory that is not an `https://` address (the value is not
/// repeated).
pub fn tls_from(
    mode: Option<&str>,
    email: Option<&str>,
    directory: Option<&str>,
    cert: Option<&str>,
    key: Option<&str>,
) -> Result<TlsSetting, ConfigError> {
    fn set(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|v| !v.is_empty())
    }
    let Some(mode) = set(mode) else {
        return Ok(TlsSetting::Off);
    };
    match mode {
        "off" => Ok(TlsSetting::Off),
        "acme" => {
            let directory = set(directory).unwrap_or(LETS_ENCRYPT_DIRECTORY);
            if directory_host(directory).is_none() {
                return Err(ConfigError::BadAcmeDirectory);
            }
            Ok(TlsSetting::Acme(AcmeSettings {
                email: set(email).map(str::to_owned),
                directory: directory.to_owned(),
            }))
        }
        "files" => match (set(cert), set(key)) {
            (Some(cert), Some(key)) => Ok(TlsSetting::Files {
                cert: PathBuf::from(cert),
                key: PathBuf::from(key),
            }),
            _ => Err(ConfigError::TlsFilesMissing),
        },
        other => Err(ConfigError::BadTls(other.to_owned())),
    }
}

/// The redirect address from `SHARECRAFT_REDIRECT_ADDR`'s value, for HTTPS on:
/// [`DEFAULT_REDIRECT_ADDR`] when unset or empty, `None` for `off`.
fn redirect_addr_from(value: Option<&str>) -> Result<Option<SocketAddr>, ConfigError> {
    let value = value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_REDIRECT_ADDR);
    if value == "off" {
        return Ok(None);
    }
    value
        .parse()
        .map(Some)
        .map_err(|_| ConfigError::BadRedirectAddr(value.to_owned()))
}

/// What the environment says about the setup client (D103).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupClientSetting {
    /// A GUID, in lower case, fixes the id.
    Fixed(String),
    /// `off` or an empty value hides every sign-in button and the setup command.
    Off,
    /// The variable is not set.
    Unset,
}

/// A database URL. It usually holds a password, so `Debug` never shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct DatabaseUrl(String);

impl DatabaseUrl {
    /// Wraps `url`.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        DatabaseUrl(url.into())
    }

    /// The URL itself, for connecting. Never print it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DatabaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[hidden]")
    }
}

/// Why the settings could not be used.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The address could not be parsed.
    #[error("SHARECRAFT_ADDR {0:?} is not an IP address and port, for example 127.0.0.1:8787")]
    BadAddr(String),
    /// The address is reachable from other machines; there is no sign-in yet.
    #[error("SHARECRAFT_ADDR {0} is not a loopback address; only local connections are allowed")]
    NotLoopback(SocketAddr),
    /// A variable is set but is not valid Unicode.
    #[error("{0} is not valid Unicode")]
    NotUnicode(&'static str),
    /// `DATABASE_URL` is unset or empty.
    #[error("DATABASE_URL is not set")]
    NoDatabase,
    /// The file size limit is not a whole number of bytes above zero.
    #[error("SHARECRAFT_MAX_FILE_BYTES {0:?} is not a number of bytes above zero")]
    BadMaxFileBytes(String),
    /// The public address is not an `https://` address.
    #[error(
        "SHARECRAFT_PUBLIC_URL {0:?} does not start with https://; production mode is HTTPS only"
    )]
    PublicUrlNotHttps(String),
    /// The public address is not a plain `https://host[:port]`.
    #[error(
        "SHARECRAFT_PUBLIC_URL {0:?} is not an address like https://share.example.com: give the \
         host in lowercase (international names in their xn-- form) and an optional port, with no \
         path, query, user name or password"
    )]
    BadPublicUrl(String),
    /// A trusted proxy entry is not an address or an allowed range.
    #[error(
        "SHARECRAFT_TRUSTED_PROXIES entry {0:?} is not an IP address or range such as 127.0.0.1 \
         or 10.0.0.0/24; ranges wider than /8 (IPv4) or /32 (IPv6) are refused"
    )]
    BadTrustedProxies(String),
    /// Trusted proxies are named, but no public address.
    #[error(
        "SHARECRAFT_TRUSTED_PROXIES is set but SHARECRAFT_PUBLIC_URL is not; set the public \
         address too to use production mode"
    )]
    ProxiesWithoutPublicUrl,
    /// The HSTS time is not a whole number of seconds.
    #[error("SHARECRAFT_HSTS_SECONDS {0:?} is not a whole number of seconds")]
    BadHstsSeconds(String),
    /// The GitHub API address is not a plain `https://` or `http://` address. The value is not
    /// repeated: it might hold a password.
    #[error(
        "SHARECRAFT_GITHUB_API is not an address like https://api.github.com: give an \
         https:// (or, for a test server, http://) address with no user name, password, query \
         or fragment"
    )]
    BadGithubApi,
    /// A live-editor setting names an editor that cannot co-author.
    #[error(
        "SHARECRAFT_LIVE_EDITORS names {0:?}; only gridcraft, wordcraft and pdfcraft can co-author"
    )]
    BadLiveEditors(String),
    /// Live editing is asked for in production mode while work it needs there is still open.
    #[error(
        "SHARECRAFT_LIVE_EDITORS is set, but editing together is not ready for production mode \
         yet: {0}. Leave SHARECRAFT_LIVE_EDITORS unset in production mode"
    )]
    LiveNotReadyForProduction(&'static str),
    /// The Graph test bases are not both loopback addresses, or only one is set. The values are
    /// not repeated.
    #[error(
        "SHARECRAFT_GRAPH_BASE and SHARECRAFT_GRAPH_LOGIN are for tests: set both to an address \
         like http://127.0.0.1:8210, or leave both unset"
    )]
    BadGraphBases,
    /// The Graph test bases are set in production mode, where Microsoft's own addresses are the
    /// only ones allowed.
    #[error(
        "SHARECRAFT_GRAPH_BASE and SHARECRAFT_GRAPH_LOGIN are for tests and are not accepted in \
         production mode. Leave both unset in production mode"
    )]
    GraphBasesInProduction,
    /// The setup client id is not a GUID. The value is not repeated.
    #[error(
        "SHARECRAFT_GRAPH_SETUP_CLIENT_ID is not an application id: give a GUID like \
         00000000-0000-0000-0000-000000000000, or off."
    )]
    BadGraphSetupClient,
    /// The secret provider settings cannot be used; the sentence says why.
    #[error("{0}")]
    SecretProvider(String),
    /// `SHARECRAFT_TLS` is on without a public address.
    #[error(
        "SHARECRAFT_TLS is on but SHARECRAFT_PUBLIC_URL is not set; set the address people will \
         use, for example https://share.example.com"
    )]
    TlsWithoutPublicUrl,
    /// `SHARECRAFT_TLS` is on and trusted proxies are named.
    #[error(
        "SHARECRAFT_TLS and SHARECRAFT_TRUSTED_PROXIES are both set; ShareCraft either serves \
         HTTPS itself or sits behind a proxy. Unset one of them"
    )]
    TlsWithProxies,
    /// `SHARECRAFT_TLS` is not a known mode.
    #[error("SHARECRAFT_TLS {0:?} is not off, acme or files")]
    BadTls(String),
    /// `SHARECRAFT_TLS=files` without both file paths.
    #[error("SHARECRAFT_TLS=files needs both SHARECRAFT_TLS_CERT and SHARECRAFT_TLS_KEY")]
    TlsFilesMissing,
    /// The redirect address could not be parsed.
    #[error(
        "SHARECRAFT_REDIRECT_ADDR {0:?} is not off or an IP address and port, for example \
         0.0.0.0:80"
    )]
    BadRedirectAddr(String),
    /// The ACME directory is not an `https://` address. The value is not repeated.
    #[error("SHARECRAFT_ACME_DIRECTORY is not an https:// address")]
    BadAcmeDirectory,
    /// `SHARECRAFT_ACME_CA` is set while the ACME directory is Let's Encrypt's.
    #[error(
        "SHARECRAFT_ACME_CA is only for tests with a test ACME authority and is not accepted \
         with Let's Encrypt. Unset it, or set SHARECRAFT_ACME_DIRECTORY to the test authority"
    )]
    AcmeCaWithLetsEncrypt,
}

/// Work editing together still needs before production mode may switch it on, in plain words.
/// Remove an entry when its work lands; with none left, production mode accepts
/// `SHARECRAFT_LIVE_EDITORS`.
/// Empty since deleted rows and columns are compacted between sessions (G5 follow-up I2); add
/// an entry here to hold production back again while a known gap is open.
const LIVE_PRODUCTION_BLOCKERS: &[&str] = &[];

/// Refuses live editors in production mode while [`LIVE_PRODUCTION_BLOCKERS`] names open work.
fn refuse_live_in_production(
    production: bool,
    live_editors: &[Editor],
    blockers: &[&'static str],
) -> Result<(), ConfigError> {
    match blockers.first() {
        Some(blocker) if production && !live_editors.is_empty() => {
            Err(ConfigError::LiveNotReadyForProduction(blocker))
        }
        _ => Ok(()),
    }
}

/// Refuses the Graph test bases in production mode.
fn refuse_graph_bases_in_production(
    production: bool,
    bases: Option<&GraphBases>,
) -> Result<(), ConfigError> {
    if production && bases.is_some() {
        Err(ConfigError::GraphBasesInProduction)
    } else {
        Ok(())
    }
}

/// The raw production-mode settings, as read from the environment.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeploymentValues<'a> {
    /// `SHARECRAFT_PUBLIC_URL`.
    pub public_url: Option<&'a str>,
    /// `SHARECRAFT_TRUSTED_PROXIES`.
    pub trusted_proxies: Option<&'a str>,
    /// `SHARECRAFT_HSTS_SECONDS`.
    pub hsts_seconds: Option<&'a str>,
    /// Whether `SHARECRAFT_TLS` is on: ShareCraft serves HTTPS itself.
    pub own_tls: bool,
}

fn live_editors_from(value: Option<&str>) -> Result<Vec<Editor>, ConfigError> {
    let mut editors = Vec::new();
    let Some(value) = value else {
        return Ok(editors);
    };
    for item in value.split(',') {
        let name = item.trim();
        if name.is_empty() {
            continue;
        }
        let editor = Editor::ALL
            .iter()
            .copied()
            .find(|editor| editor.id() == name && crate::editors::live_format_of(*editor).is_some())
            .ok_or_else(|| ConfigError::BadLiveEditors(name.to_owned()))?;
        if !editors.contains(&editor) {
            editors.push(editor);
        }
    }
    Ok(editors)
}

impl Config {
    /// The configured file-share creation batch, normalized to the documented safe range.
    #[must_use]
    pub(crate) const fn normalized_source_create_batch_size(&self) -> usize {
        normalize_source_create_batch_size(self.source_create_batch_size)
    }

    /// Reads `SHARECRAFT_ADDR`, `SHARECRAFT_DATA`, `SHARECRAFT_WEB`, `SHARECRAFT_EDITORS_DIR` and
    /// `SHARECRAFT_MAX_FILE_BYTES` and `SHARECRAFT_GITHUB_API`, using the defaults for any that
    /// are unset, and `DATABASE_URL`, which is required. Also reads the production-mode and
    /// HTTPS settings.
    ///
    /// # Errors
    /// `BadAddr` or `NotLoopback` for an unusable address, `BadMaxFileBytes` for an unusable
    /// limit, `BadGithubApi` for an unusable GitHub address, `NotUnicode` for an unreadable
    /// variable, `NoDatabase` when `DATABASE_URL` is unset or empty, the errors of [`tls_from`],
    /// `BadRedirectAddr`, and the production-mode errors of [`Deployment::from_values`].
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_reader(&read_var)
    }

    /// Like [`Config::from_env`], with each variable's value from `lookup` instead of the
    /// process environment (`None` for one that is not set): for checking a settings file
    /// before it is written (ruling R1).
    ///
    /// # Errors
    /// As [`Config::from_env`].
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        Self::from_reader(&|name| Ok(lookup(name)))
    }

    /// Builds the settings, reading each variable through `read_var`.
    fn from_reader(
        read_var: &dyn Fn(&'static str) -> Result<Option<String>, ConfigError>,
    ) -> Result<Self, ConfigError> {
        let addr = read_var("SHARECRAFT_ADDR")?;
        let data = read_var("SHARECRAFT_DATA")?;
        let web = read_var("SHARECRAFT_WEB")?;
        let editors = read_var("SHARECRAFT_EDITORS_DIR")?;
        let max_file_bytes = read_var("SHARECRAFT_MAX_FILE_BYTES")?;
        let database = read_var(DATABASE_VARIABLE)?;
        let public_url = read_var("SHARECRAFT_PUBLIC_URL")?;
        let trusted_proxies = read_var("SHARECRAFT_TRUSTED_PROXIES")?;
        let hsts_seconds = read_var("SHARECRAFT_HSTS_SECONDS")?;
        let github_api = github_api_from(read_var("SHARECRAFT_GITHUB_API")?.as_deref())?;
        let live_editors = live_editors_from(read_var("SHARECRAFT_LIVE_EDITORS")?.as_deref())?;
        let graph_test_bases = graph_test_bases_from(
            read_var("SHARECRAFT_GRAPH_BASE")?.as_deref(),
            read_var("SHARECRAFT_GRAPH_LOGIN")?.as_deref(),
        )?;
        let tls_mode = read_var("SHARECRAFT_TLS")?;
        let acme_email = read_var("SHARECRAFT_ACME_EMAIL")?;
        let acme_directory = read_var("SHARECRAFT_ACME_DIRECTORY")?;
        let tls_cert = read_var("SHARECRAFT_TLS_CERT")?;
        let tls_key = read_var("SHARECRAFT_TLS_KEY")?;
        let redirect_addr = read_var("SHARECRAFT_REDIRECT_ADDR")?;
        let acme_ca = read_var("SHARECRAFT_ACME_CA")?;
        let mut config = Self::from_values_tls(
            DeploymentValues {
                public_url: public_url.as_deref(),
                trusted_proxies: trusted_proxies.as_deref(),
                hsts_seconds: hsts_seconds.as_deref(),
                own_tls: false,
            },
            TlsValues {
                mode: tls_mode.as_deref(),
                email: acme_email.as_deref(),
                directory: acme_directory.as_deref(),
                cert: tls_cert.as_deref(),
                key: tls_key.as_deref(),
                redirect_addr: redirect_addr.as_deref(),
                acme_ca: acme_ca.as_deref(),
            },
            addr.as_deref(),
            data.as_deref(),
            web.as_deref(),
            database.as_deref(),
            editors.as_deref(),
            max_file_bytes.as_deref(),
        )?;
        refuse_live_in_production(
            config.deployment.is_production(),
            &live_editors,
            LIVE_PRODUCTION_BLOCKERS,
        )?;
        refuse_graph_bases_in_production(
            config.deployment.is_production(),
            graph_test_bases.as_ref(),
        )?;
        config.github_api = github_api;
        config.live_editors = live_editors;
        config.graph_test_bases = graph_test_bases;
        config.graph_setup_client =
            graph_setup_client_from(read_var("SHARECRAFT_GRAPH_SETUP_CLIENT_ID")?.as_deref())?;
        config.secret_provider = SecretProviderSettings::from_values(
            read_var(crate::secret_provider::URL_VARIABLE)?.as_deref(),
            read_var(crate::secret_provider::TOKEN_FILE_VARIABLE)?.as_deref(),
        )
        .map_err(ConfigError::SecretProvider)?;
        Ok(config)
    }

    /// [`Config::from_values_in`] with the HTTPS settings, which decide `own_tls`.
    #[allow(clippy::too_many_arguments)]
    fn from_values_tls(
        deployment: DeploymentValues<'_>,
        tls: TlsValues<'_>,
        addr: Option<&str>,
        data_dir: Option<&str>,
        web_dir: Option<&str>,
        database_url: Option<&str>,
        editors_dir: Option<&str>,
        max_file_bytes: Option<&str>,
    ) -> Result<Self, ConfigError> {
        let setting = tls_from(tls.mode, tls.email, tls.directory, tls.cert, tls.key)?;
        let own_tls = setting != TlsSetting::Off;
        let mut config = Self::from_values_in(
            DeploymentValues {
                own_tls,
                ..deployment
            },
            addr,
            data_dir,
            web_dir,
            database_url,
            editors_dir,
            max_file_bytes,
        )?;
        if own_tls {
            config.redirect_addr = redirect_addr_from(tls.redirect_addr)?;
        }
        config.acme_ca = acme_ca_from(&setting, tls.acme_ca)?;
        config.tls = setting;
        Ok(config)
    }

    /// Like [`Config::from_values`], in the mode `deployment` describes: production mode when
    /// it names a public address, which allows a listening address that is not loopback.
    ///
    /// # Errors
    /// As [`Config::from_values`], and the production-mode errors of
    /// [`Deployment::from_values`].
    pub fn from_values_in(
        deployment: DeploymentValues<'_>,
        addr: Option<&str>,
        data_dir: Option<&str>,
        web_dir: Option<&str>,
        database_url: Option<&str>,
        editors_dir: Option<&str>,
        max_file_bytes: Option<&str>,
    ) -> Result<Self, ConfigError> {
        let deployment = Deployment::from_values(
            deployment.public_url,
            deployment.trusted_proxies,
            deployment.hsts_seconds,
            deployment.own_tls,
        )?;
        let own_tls = deployment
            .production()
            .is_some_and(|p| p.front == Front::OwnTls);
        let production = deployment.is_production();
        let mut config = Self::from_values(
            if production { None } else { addr },
            data_dir,
            web_dir,
            database_url,
            editors_dir,
            max_file_bytes,
        )?;
        if production {
            let default = if own_tls {
                DEFAULT_TLS_ADDR
            } else {
                DEFAULT_ADDR
            };
            config.addr = parse_any_addr(addr.unwrap_or(default))?;
        }
        config.deployment = deployment;
        Ok(config)
    }

    /// Builds the settings from the given values, using the defaults for any that are `None`,
    /// except the database URL, which has none.
    ///
    /// # Errors
    /// `BadAddr` or `NotLoopback` for an unusable address, `NoDatabase` for a missing or empty
    /// database URL, `BadMaxFileBytes` for a limit that is not a number above zero.
    pub fn from_values(
        addr: Option<&str>,
        data_dir: Option<&str>,
        web_dir: Option<&str>,
        database_url: Option<&str>,
        editors_dir: Option<&str>,
        max_file_bytes: Option<&str>,
    ) -> Result<Self, ConfigError> {
        let addr = parse_addr(addr.unwrap_or(DEFAULT_ADDR))?;
        let database_url = database_url_from(database_url)?;
        let max_file_bytes = match max_file_bytes {
            None => DEFAULT_MAX_FILE_BYTES,
            Some(text) => match text.trim().parse::<u64>() {
                Ok(bytes) if bytes > 0 => bytes,
                _ => return Err(ConfigError::BadMaxFileBytes(text.to_owned())),
            },
        };
        Ok(Self {
            addr,
            deployment: Deployment::Development,
            tls: TlsSetting::Off,
            redirect_addr: None,
            acme_ca: None,
            data_dir: PathBuf::from(data_dir.unwrap_or(DEFAULT_DATA)),
            web_dir: PathBuf::from(web_dir.unwrap_or(DEFAULT_WEB)),
            checkpoint_idle: Duration::from_secs(2),
            checkpoint_max: Duration::from_secs(30),
            room_grace: Duration::from_secs(60),
            write_timeout: Duration::from_secs(10),
            ws_ping_every: Duration::from_secs(30),
            live_editors: Vec::new(),
            live_heartbeat: Duration::from_secs(60),
            library_keepalive: Duration::from_secs(25),
            fast_check_every: Duration::from_secs(3),
            fast_check_tenant_gap: Duration::from_secs(1),
            live_checkpoint_quiet: crate::live_room::CHECKPOINT_QUIET,
            live_checkpoint_wait: crate::live_room::CHECKPOINT_WAIT,
            live_ticket_lifetime: crate::live_room::TICKET_LIFETIME,
            live_limits: LiveLimits::default(),
            database_url,
            editors_dir: PathBuf::from(editors_dir.unwrap_or(DEFAULT_EDITORS)),
            max_file_bytes,
            upload_idle: Duration::from_secs(60),
            github_api: DEFAULT_GITHUB_API.to_owned(),
            source_create_batch_size: DEFAULT_SOURCE_CREATE_BATCH_SIZE,
            s3_plain_loopback: false,
            secret_provider: None,
            graph_test_bases: None,
            graph_setup_client: SetupClientSetting::Unset,
            share_lock_retry_first: Duration::from_secs(30),
            share_lock_retry_max: Duration::from_secs(5 * 60),
            share_temp_stale: Duration::from_secs(30 * 60),
            github_commit_quiet: Duration::from_secs(20),
            github_commit_oldest: Duration::from_secs(2 * 60),
            github_commit_max_entries: 100,
            github_pace_gap: Duration::from_secs(1),
            github_pace_hourly: 400,
            github_room_commit_every: Duration::from_secs(10 * 60),
            github_move_retries: 5,
            github_move_wait: Duration::from_secs(60),
            list_migration: ListMigrationSettings::default(),
        })
    }
}

/// The variable naming the database.
const DATABASE_VARIABLE: &str = "DATABASE_URL";

/// Reads `DATABASE_URL` alone, for commands that need only the database.
///
/// # Errors
/// `NoDatabase` when it is unset or empty, `NotUnicode` when it is unreadable.
pub fn database_url_from_env() -> Result<DatabaseUrl, ConfigError> {
    database_url_from(read_var(DATABASE_VARIABLE)?.as_deref())
}

/// The database URL from `value`, trimmed; `NoDatabase` when it is missing or empty.
fn database_url_from(value: Option<&str>) -> Result<DatabaseUrl, ConfigError> {
    match value.map(str::trim) {
        Some(url) if !url.is_empty() => Ok(DatabaseUrl::new(url)),
        _ => Err(ConfigError::NoDatabase),
    }
}

/// The GitHub API address from `SHARECRAFT_GITHUB_API`'s value: [`DEFAULT_GITHUB_API`] when it
/// is unset, otherwise the value trimmed and without a trailing `/`. A set value may be
/// `http://` (a test server); only setting the variable explicitly allows that.
///
/// # Errors
/// `BadGithubApi` for a value that is not an `https://` or `http://` address with a host, or
/// that holds a user name, password, query or fragment.
pub fn github_api_from(value: Option<&str>) -> Result<String, ConfigError> {
    let Some(value) = value else {
        return Ok(DEFAULT_GITHUB_API.to_owned());
    };
    let bad = || ConfigError::BadGithubApi;
    let trimmed = value.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(bad)?;
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty() || rest.contains(['@', '?', '#', ' ', '\\']) {
        return Err(bad());
    }
    Ok(trimmed.to_owned())
}

/// The Graph test bases from `SHARECRAFT_GRAPH_BASE` and `SHARECRAFT_GRAPH_LOGIN`: `None` when
/// both are unset, the bases when both are `http://127.0.0.1:<port>`.
///
/// # Errors
/// `BadGraphBases` for any other value, or when only one is set.
pub fn graph_test_bases_from(
    base: Option<&str>,
    login: Option<&str>,
) -> Result<Option<GraphBases>, ConfigError> {
    match (base, login) {
        (None, None) => Ok(None),
        (Some(base), Some(login)) => GraphBases::loopback(base, login)
            .map(Some)
            .ok_or(ConfigError::BadGraphBases),
        _ => Err(ConfigError::BadGraphBases),
    }
}

/// The setup client setting from `SHARECRAFT_GRAPH_SETUP_CLIENT_ID`'s value: `Unset` when the
/// variable is missing, `Off` for `off` or an empty value (no sign-in), `Fixed` with a GUID in
/// lower case.
///
/// # Errors
/// `BadGraphSetupClient` for anything else; the value is not repeated.
pub fn graph_setup_client_from(value: Option<&str>) -> Result<SetupClientSetting, ConfigError> {
    let Some(value) = value else {
        return Ok(SetupClientSetting::Unset);
    };
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("off") {
        return Ok(SetupClientSetting::Off);
    }
    if crate::graph_auth::is_guid(value) {
        Ok(SetupClientSetting::Fixed(value.to_ascii_lowercase()))
    } else {
        Err(ConfigError::BadGraphSetupClient)
    }
}

/// Parses a listening address, any IP address and port, for production mode.
///
/// # Errors
/// `BadAddr` if `s` is not an IP address and port.
pub fn parse_any_addr(s: &str) -> Result<SocketAddr, ConfigError> {
    s.trim()
        .parse()
        .map_err(|_| ConfigError::BadAddr(s.to_owned()))
}

/// Parses a listening address and refuses any that is not loopback, for development mode.
///
/// # Errors
/// `BadAddr` if `s` is not an IP address and port, `NotLoopback` if the host is not a loopback
/// address.
pub fn parse_addr(s: &str) -> Result<SocketAddr, ConfigError> {
    let addr: SocketAddr = s
        .trim()
        .parse()
        .map_err(|_| ConfigError::BadAddr(s.to_owned()))?;
    if !addr.ip().is_loopback() {
        return Err(ConfigError::NotLoopback(addr));
    }
    Ok(addr)
}

fn read_var(name: &'static str) -> Result<Option<String>, ConfigError> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(ConfigError::NotUnicode(name)),
    }
}

/// How much unsaved work a live log may hold since its verified base, counted in entries
/// (cancel records included) and payload bytes. At a warning threshold the room asks for a
/// checkpoint at once; at a hard limit it pauses new changes until a checkpoint is verified.
/// The same limits bound the catch-up a joining client is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveLimits {
    pub warn_entries: u64,
    pub warn_bytes: u64,
    pub hard_entries: u64,
    pub hard_bytes: u64,
}

impl Default for LiveLimits {
    /// The adopted values (plan G4, proposal 2): warn at 4,000 entries or 48 MiB, pause at
    /// 5,000 entries or 64 MiB.
    fn default() -> Self {
        Self {
            warn_entries: 4_000,
            warn_bytes: 48 * 1024 * 1024,
            hard_entries: 5_000,
            hard_bytes: 64 * 1024 * 1024,
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    #[test]
    fn live_editors_default_stays_empty() {
        assert_eq!(live_editors_from(None).unwrap(), Vec::new());
    }

    #[test]
    fn live_editors_reads_gridcraft_and_refuses_one_seat_editors() {
        assert_eq!(
            live_editors_from(Some(" gridcraft ")).unwrap(),
            vec![Editor::GridCraft]
        );
        for value in ["solidcraft", "unknown"] {
            assert!(live_editors_from(Some(value)).is_err(), "{value}");
        }
    }

    #[test]
    fn live_editors_accepts_pdfcraft() {
        assert_eq!(
            live_editors_from(Some("gridcraft, pdfcraft,pdfcraft")).unwrap(),
            vec![Editor::GridCraft, Editor::PdfCraft]
        );
    }

    #[test]
    fn live_editors_accept_wordcraft_and_both() {
        assert_eq!(
            live_editors_from(Some("wordcraft")).unwrap(),
            vec![Editor::WordCraft]
        );
        assert_eq!(
            live_editors_from(Some("gridcraft, wordcraft,gridcraft,wordcraft")).unwrap(),
            vec![Editor::GridCraft, Editor::WordCraft]
        );
        assert!(matches!(
            live_editors_from(Some("wordcraft,unknown")),
            Err(ConfigError::BadLiveEditors(name)) if name == "unknown"
        ));
    }

    #[test]
    fn production_refuses_live_editors_while_work_is_open() {
        let live = [Editor::GridCraft];
        let open: &[&str] = &["a known gap"];
        let refused = refuse_live_in_production(true, &live, open);
        assert!(
            matches!(
                refused,
                Err(ConfigError::LiveNotReadyForProduction(blocker)) if blocker == open[0]
            ),
            "{refused:?}"
        );
        // Development mode, and production without live editors, start as before.
        assert!(refuse_live_in_production(false, &live, open).is_ok());
        assert!(refuse_live_in_production(true, &[], open).is_ok());
        // With no work open, as now, production mode accepts live editors.
        assert!(refuse_live_in_production(true, &live, LIVE_PRODUCTION_BLOCKERS).is_ok());
    }

    #[test]
    fn defaults_are_local() {
        let c =
            Config::from_values(None, None, None, Some("postgres://local"), None, None).unwrap();
        assert_eq!(c.addr, "127.0.0.1:8787".parse().unwrap());
        assert_eq!(c.data_dir, PathBuf::from("./data"));
        assert_eq!(c.web_dir, PathBuf::from("./web"));
        assert_eq!(c.checkpoint_idle, Duration::from_secs(2));
        assert_eq!(c.checkpoint_max, Duration::from_secs(30));
        assert_eq!(c.room_grace, Duration::from_secs(60));
        assert_eq!(c.write_timeout, Duration::from_secs(10));
        assert!(c.live_editors.is_empty());
        assert_eq!(c.live_heartbeat, Duration::from_secs(60));
        assert_eq!(c.live_checkpoint_quiet, Duration::from_secs(15));
        assert_eq!(c.live_checkpoint_wait, Duration::from_secs(120));
        assert_eq!(c.live_ticket_lifetime, Duration::from_secs(120));
        assert_eq!(c.editors_dir, PathBuf::from("./editors"));
        assert_eq!(c.max_file_bytes, 10 * 1024 * 1024 * 1024);
        assert_eq!(c.github_api, "https://api.github.com");
        assert_eq!(c.source_create_batch_size, DEFAULT_SOURCE_CREATE_BATCH_SIZE);
    }

    #[test]
    fn source_create_batch_size_is_normalized_to_the_safe_range() {
        assert_eq!(normalize_source_create_batch_size(0), 1);
        assert_eq!(normalize_source_create_batch_size(1), 1);
        assert_eq!(normalize_source_create_batch_size(1_000_000), 1_000);
        assert_eq!(normalize_source_create_batch_size(usize::MAX), 1_000);
    }

    #[test]
    fn github_api_is_https_unless_set_explicitly() {
        assert_eq!(github_api_from(None).unwrap(), "https://api.github.com");
        assert_eq!(
            github_api_from(Some(" https://ghe.example.com/api/v3/ ")).unwrap(),
            "https://ghe.example.com/api/v3"
        );
        // A test server: plain HTTP, only because the variable was set.
        assert_eq!(
            github_api_from(Some("http://127.0.0.1:4567")).unwrap(),
            "http://127.0.0.1:4567"
        );
        for bad in [
            "",
            "api.github.com",
            "ftp://api.github.com",
            "https://",
            "https://user:pw@api.github.com",
            "https://api.github.com?x=1",
            "https://api.github.com#frag",
        ] {
            assert_eq!(github_api_from(Some(bad)), Err(ConfigError::BadGithubApi));
        }
    }

    #[test]
    fn graph_test_bases_are_loopback_or_unset() {
        assert_eq!(graph_test_bases_from(None, None), Ok(None));
        let bases = graph_test_bases_from(
            Some("http://127.0.0.1:8210"),
            Some("http://127.0.0.1:8210/"),
        )
        .unwrap()
        .unwrap();
        assert!(bases.is_loopback());
        assert_eq!(bases.graph.as_str(), "http://127.0.0.1:8210/");
        for (base, login) in [
            (Some("http://127.0.0.1:8210"), None),
            (None, Some("http://127.0.0.1:8210")),
            (
                Some("https://graph.microsoft.com"),
                Some("http://127.0.0.1:8210"),
            ),
            (
                Some("http://127.0.0.1:8210"),
                Some("http://evil.example.com:8210"),
            ),
            (Some("http://0.0.0.0:8210"), Some("http://127.0.0.1:8210")),
        ] {
            assert_eq!(
                graph_test_bases_from(base, login),
                Err(ConfigError::BadGraphBases),
                "{base:?} {login:?}"
            );
        }
        let defaults =
            Config::from_values(None, None, None, Some("postgres://local"), None, None).unwrap();
        assert_eq!(defaults.graph_test_bases, None);
    }

    #[test]
    fn setup_client_unset_is_unset() {
        assert_eq!(graph_setup_client_from(None), Ok(SetupClientSetting::Unset));
    }

    #[test]
    fn setup_client_off_or_empty_hides() {
        for hidden in ["off", "OFF", "", "  "] {
            assert_eq!(
                graph_setup_client_from(Some(hidden)),
                Ok(SetupClientSetting::Off),
                "{hidden:?}"
            );
        }
    }

    #[test]
    fn setup_client_guid_is_lowercased() {
        assert_eq!(
            graph_setup_client_from(Some(" 3A5B1C2D-0000-4000-8000-1234567890AB ")),
            Ok(SetupClientSetting::Fixed(
                "3a5b1c2d-0000-4000-8000-1234567890ab".to_owned()
            ))
        );
    }

    #[test]
    fn setup_client_bad_value_refuses_without_echo() {
        let bad = "not-a-guid-secret-looking-value";
        let error = graph_setup_client_from(Some(bad)).unwrap_err();
        assert_eq!(error, ConfigError::BadGraphSetupClient);
        assert!(!error.to_string().contains(bad));
    }

    #[test]
    fn production_refuses_the_graph_test_bases() {
        let bases =
            graph_test_bases_from(Some("http://127.0.0.1:8210"), Some("http://127.0.0.1:8210"))
                .unwrap();
        assert_eq!(
            refuse_graph_bases_in_production(true, bases.as_ref()),
            Err(ConfigError::GraphBasesInProduction)
        );
        assert!(refuse_graph_bases_in_production(false, bases.as_ref()).is_ok());
        assert!(refuse_graph_bases_in_production(true, None).is_ok());
    }

    #[test]
    fn editors_directory_and_file_limit_can_be_set() {
        let c = Config::from_values(
            None,
            None,
            None,
            Some("postgres://local"),
            Some("/srv/editors"),
            Some(" 1048576 "),
        )
        .unwrap();
        assert_eq!(c.editors_dir, PathBuf::from("/srv/editors"));
        assert_eq!(c.max_file_bytes, 1_048_576);
    }

    #[test]
    fn unusable_file_limit_is_an_error() {
        for bad in ["", "0", "-5", "lots", "1.5"] {
            let result =
                Config::from_values(None, None, None, Some("postgres://local"), None, Some(bad));
            assert_eq!(result, Err(ConfigError::BadMaxFileBytes(bad.into())));
        }
    }

    fn values<'a>(public: Option<&'a str>, proxies: Option<&'a str>) -> DeploymentValues<'a> {
        DeploymentValues {
            public_url: public,
            trusted_proxies: proxies,
            hsts_seconds: None,
            own_tls: false,
        }
    }

    fn config_in(
        public: Option<&str>,
        proxies: Option<&str>,
        addr: Option<&str>,
    ) -> Result<Config, ConfigError> {
        Config::from_values_in(
            values(public, proxies),
            addr,
            None,
            None,
            Some("postgres://local"),
            None,
            None,
        )
    }

    fn https(
        public: Option<&str>,
        proxies: Option<&str>,
        tls: TlsValues<'_>,
    ) -> Result<Config, ConfigError> {
        Config::from_values_tls(
            values(public, proxies),
            tls,
            None,
            None,
            None,
            Some("postgres://local"),
            None,
            None,
        )
    }

    fn mode(mode: &str) -> TlsValues<'_> {
        TlsValues {
            mode: Some(mode),
            ..TlsValues::default()
        }
    }

    const PUBLIC: Option<&str> = Some("https://share.example.com");

    #[test]
    fn tls_unset_is_off_and_nothing_changes() {
        for public in [None, PUBLIC] {
            let today = config_in(public, None, None).unwrap();
            for tls in [TlsValues::default(), mode("off"), mode(" ")] {
                let c = https(public, None, tls).unwrap();
                assert_eq!(c, today);
                assert_eq!(c.tls, TlsSetting::Off);
                assert_eq!(c.redirect_addr, None);
            }
        }
        // With HTTPS off the other HTTPS settings are not read.
        let ignored = TlsValues {
            directory: Some("http://example.com/dir"),
            redirect_addr: Some("nowhere"),
            ..TlsValues::default()
        };
        assert_eq!(
            https(None, None, ignored).unwrap(),
            config_in(None, None, None).unwrap()
        );
    }

    #[test]
    fn tls_files_needs_both_paths() {
        for (cert, key) in [
            (Some("cert.pem"), None),
            (None, Some("key.pem")),
            (Some("cert.pem"), Some("  ")),
            (None, None),
        ] {
            assert_eq!(
                tls_from(Some("files"), None, None, cert, key),
                Err(ConfigError::TlsFilesMissing),
                "{cert:?} {key:?}"
            );
        }
        assert_eq!(
            tls_from(Some("files"), None, None, Some("cert.pem"), Some("key.pem")),
            Ok(TlsSetting::Files {
                cert: PathBuf::from("cert.pem"),
                key: PathBuf::from("key.pem"),
            })
        );
    }

    #[test]
    fn tls_mode_unknown() {
        assert_eq!(
            https(PUBLIC, None, mode("yes")),
            Err(ConfigError::BadTls("yes".into()))
        );
    }

    #[test]
    fn tls_without_public_url() {
        assert_eq!(
            https(None, None, mode("acme")),
            Err(ConfigError::TlsWithoutPublicUrl)
        );
    }

    #[test]
    fn tls_with_proxies() {
        assert_eq!(
            https(PUBLIC, Some("127.0.0.1"), mode("acme")),
            Err(ConfigError::TlsWithProxies)
        );
        // Empty is unset, as without HTTPS.
        assert!(https(PUBLIC, Some("  "), mode("acme")).is_ok());
    }

    #[test]
    fn tls_defaults() {
        let c = https(PUBLIC, None, mode("acme")).unwrap();
        assert_eq!(c.addr, "0.0.0.0:443".parse().unwrap());
        assert_eq!(c.redirect_addr, Some("0.0.0.0:80".parse().unwrap()));
        assert_eq!(
            c.tls,
            TlsSetting::Acme(AcmeSettings {
                email: None,
                directory: LETS_ENCRYPT_DIRECTORY.to_owned(),
            })
        );
        assert_eq!(
            c.deployment.production().map(|p| &p.front),
            Some(&Front::OwnTls)
        );
        assert_eq!(
            tls_from(
                Some("acme"),
                Some(" admin@example.com "),
                Some("https://acme.example.com/dir"),
                None,
                None
            ),
            Ok(TlsSetting::Acme(AcmeSettings {
                email: Some("admin@example.com".into()),
                directory: "https://acme.example.com/dir".into(),
            }))
        );
    }

    #[test]
    fn redirect_off() {
        let redirect = |value| {
            let tls = TlsValues {
                redirect_addr: Some(value),
                ..mode("acme")
            };
            https(PUBLIC, None, tls).map(|c| c.redirect_addr)
        };
        assert_eq!(redirect("off"), Ok(None));
        assert_eq!(
            redirect("127.0.0.1:8080"),
            Ok(Some("127.0.0.1:8080".parse().unwrap()))
        );
        assert_eq!(
            redirect("nowhere"),
            Err(ConfigError::BadRedirectAddr("nowhere".into()))
        );
    }

    #[test]
    fn acme_directory_must_be_https() {
        for bad in [
            "http://example.com/dir",
            "https://",
            "example.com/dir",
            "https://x@example.com/dir",
            "https://x:y@example.com/dir",
            "https://x@acme-v02.api.letsencrypt.org/directory",
        ] {
            let error = tls_from(Some("acme"), None, Some(bad), None, None).unwrap_err();
            assert_eq!(error, ConfigError::BadAcmeDirectory, "{bad}");
            assert!(!error.to_string().contains("example.com/dir"));
        }
    }

    // SHARECRAFT_ACME_CA trusts a test authority: refused with Let's Encrypt (production or
    // staging), read only with acme mode.
    #[test]
    fn acme_ca_only_with_a_test_authority() {
        let with = |directory: Option<&'static str>, ca: Option<&'static str>| {
            https(
                PUBLIC,
                None,
                TlsValues {
                    directory,
                    acme_ca: ca,
                    ..mode("acme")
                },
            )
            .map(|c| c.acme_ca)
        };
        for directory in [
            None,
            Some(LETS_ENCRYPT_DIRECTORY),
            Some("https://acme-staging-v02.api.letsencrypt.org/directory"),
            Some("https://ACME-V02.API.LETSENCRYPT.ORG:443/directory"),
            Some("https://acme-v02.api.letsencrypt.org./directory"),
        ] {
            assert_eq!(
                with(directory, Some("/tmp/pebble.pem")),
                Err(ConfigError::AcmeCaWithLetsEncrypt),
                "{directory:?}"
            );
            assert_eq!(with(directory, None), Ok(None));
            assert_eq!(with(directory, Some("  ")), Ok(None));
        }
        assert_eq!(
            with(Some("https://localhost:14000/dir"), Some("/tmp/pebble.pem")),
            Ok(Some(PathBuf::from("/tmp/pebble.pem")))
        );
        // A user name in front of Let's Encrypt's host is no way round: the address is refused.
        assert_eq!(
            with(
                Some("https://x@acme-v02.api.letsencrypt.org/directory"),
                Some("/tmp/pebble.pem")
            ),
            Err(ConfigError::BadAcmeDirectory)
        );
        // Not read in another mode.
        let files = TlsValues {
            cert: Some("cert.pem"),
            key: Some("key.pem"),
            acme_ca: Some("/tmp/pebble.pem"),
            ..mode("files")
        };
        assert_eq!(https(PUBLIC, None, files).unwrap().acme_ca, None);
    }

    #[test]
    fn unset_public_url_is_development() {
        let c = config_in(None, None, None).unwrap();
        assert_eq!(c.deployment, Deployment::Development);
        let plain =
            Config::from_values(None, None, None, Some("postgres://local"), None, None).unwrap();
        assert_eq!(c, plain);
        assert_eq!(
            config_in(None, None, Some("0.0.0.0:8787")),
            Err(ConfigError::NotLoopback("0.0.0.0:8787".parse().unwrap()))
        );
    }

    #[test]
    fn production_allows_any_listen_address() {
        let public = Some("https://share.example.com");
        let c = config_in(public, None, Some("0.0.0.0:8787")).unwrap();
        assert!(c.deployment.is_production());
        assert_eq!(c.addr, "0.0.0.0:8787".parse().unwrap());
        let default = config_in(public, None, None).unwrap();
        assert_eq!(default.addr, "127.0.0.1:8787".parse().unwrap());
        assert_eq!(
            config_in(public, None, Some("nowhere")),
            Err(ConfigError::BadAddr("nowhere".into()))
        );
    }

    #[test]
    fn proxies_without_public_url_refused() {
        assert_eq!(
            config_in(None, Some("127.0.0.1"), None),
            Err(ConfigError::ProxiesWithoutPublicUrl)
        );
        assert_eq!(
            config_in(Some("http://share.example.com"), None, None),
            Err(ConfigError::PublicUrlNotHttps(
                "http://share.example.com".into()
            ))
        );
    }

    #[test]
    fn unparseable_address_is_an_error() {
        assert_eq!(
            parse_addr("localhost"),
            Err(ConfigError::BadAddr("localhost".into()))
        );
    }
}
