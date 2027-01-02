//! Let's Encrypt for ShareCraft's own HTTPS (`SHARECRAFT_TLS=acme`): ShareCraft gets its own
//! certificate from an ACME authority and renews it, answering the TLS-ALPN-01 challenge on its
//! HTTPS listener (ruling P1).
//!
//! The account key and the certificate are kept in `<data>/tls/` (`account.json`, `cert.pem`,
//! `key.pem`), each written to a temporary file and renamed into place. A cached certificate is
//! served at start without asking the authority. A certificate is asked for when there is none,
//! and renewed from [`RENEW_BEFORE`] before it expires; a failed attempt is tried again after
//! [`RETRY_FIRST`], doubling up to [`RETRY_MAX`]. Every attempt and its outcome is logged, and the
//! last one is kept in [`HttpsStatus`] for the Admin centre.
//!
//! An account that was made but cannot be saved is kept in memory and saved by a later attempt,
//! rather than another being made. An account the authority refuses as gone (deactivated,
//! revoked or unknown) is replaced, at most once an attempt, and a replacement not again until
//! an order on it has been accepted; the old file is kept as `account.json.old`.
//!
//! While there is no certificate the listener answers only the challenge: every other handshake
//! is refused (see [`tls::Resolver`]). Nothing is ever served over plain HTTP.

use std::error::Error as StdError;
use std::future::Future;
use std::io::Write as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use axum::body::Bytes;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, BodyWrapper, BytesResponse, ChallengeType,
    HttpClient, Identifier, NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use rustls::sign::CertifiedKey;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::task::JoinHandle;

use crate::config::AcmeSettings;
use crate::tls::{self, Resolver};

/// How long before its expiry a certificate is renewed.
pub const RENEW_BEFORE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// The wait after a first failed attempt; it doubles with each failure ...
pub const RETRY_FIRST: Duration = Duration::from_secs(5 * 60);
/// ... up to this.
pub const RETRY_MAX: Duration = Duration::from_secs(6 * 60 * 60);
/// A long wait for the renewal date is taken in steps of at most this, so a clock that jumps
/// (a machine that slept) is noticed.
const RECHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// The longest one request to the authority may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How the order is polled while the authority checks the challenge and issues the certificate.
const POLL: RetryPolicy = RetryPolicy::new()
    .initial_delay(Duration::from_secs(1))
    .backoff(1.5)
    .timeout(Duration::from_secs(120));

/// The account file: the authority's directory and the account's credentials (its key).
const ACCOUNT_FILE: &str = "account.json";
/// The account file of the account that was replaced, at the same authority.
const OLD_ACCOUNT_FILE: &str = "account.json.old";
/// The certificate chain, server certificate first, as PEM.
const CERT_FILE: &str = "cert.pem";
/// The certificate's private key, as PEM.
const KEY_FILE: &str = "key.pem";

/// What the Admin centre shows about ShareCraft's own HTTPS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpsStatus {
    /// `"off"`, `"acme"` or `"files"`.
    pub mode: &'static str,
    /// When the certificate served now expires.
    pub expires: Option<OffsetDateTime>,
    /// Why the last attempt to get a certificate failed; `None` once one succeeds.
    pub last_error: Option<String>,
    /// When a certificate was last asked for.
    pub last_attempt: Option<OffsetDateTime>,
}

impl HttpsStatus {
    /// The status of `mode` before anything has happened.
    #[must_use]
    pub fn new(mode: &'static str) -> Self {
        Self {
            mode,
            expires: None,
            last_error: None,
            last_attempt: None,
        }
    }
}

/// Where the account key and the certificate are kept: `<data>/tls`.
#[must_use]
pub fn tls_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("tls")
}

/// [`RENEW_BEFORE`] before `expiry`: when a certificate of 60 days or more that expires then is
/// renewed. The renewal itself follows [`renewal_due`], which also handles shorter lifetimes.
#[must_use]
pub fn renew_at(expiry: OffsetDateTime) -> OffsetDateTime {
    time::Duration::try_from(RENEW_BEFORE)
        .ok()
        .and_then(|before| expiry.checked_sub(before))
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// When a certificate valid from `not_before` to `not_after` is renewed: once less than
/// [`RENEW_BEFORE`] or half its lifetime is left, whichever is shorter. So any certificate of
/// 60 days or more (Let's Encrypt's 90, or 64) is renewed 30 days before it expires, and a
/// short-lived one is not renewed the moment it arrives. One whose lifetime is not positive is
/// due at once; [`run`] still waits at least [`RETRY_FIRST`] after a success.
#[must_use]
pub fn renewal_due(not_before: OffsetDateTime, not_after: OffsetDateTime) -> OffsetDateTime {
    let lifetime = not_after - not_before;
    if lifetime <= time::Duration::ZERO {
        return not_after;
    }
    let before = time::Duration::try_from(RENEW_BEFORE)
        .unwrap_or(time::Duration::MAX)
        .min(lifetime / 2_i32);
    not_after.checked_sub(before).unwrap_or(not_before)
}

/// The earliest a certificate valid from `not_before` to `not_after`, got at `now`, is renewed:
/// half its lifetime later (or when it expires, if sooner), and at least [`RETRY_FIRST`] later
/// whatever its dates say.
fn renewal_floor(
    now: OffsetDateTime,
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
) -> OffsetDateTime {
    let lifetime: time::Duration = not_after - not_before;
    let half = (lifetime / 2_i32).min(not_after - now);
    let least = time::Duration::try_from(RETRY_FIRST).unwrap_or(time::Duration::ZERO);
    now.checked_add(half.max(least)).unwrap_or(not_after)
}

/// The `notBefore` and `notAfter` dates of `key`'s certificate.
fn validity(key: &CertifiedKey) -> Option<(OffsetDateTime, OffsetDateTime)> {
    let (_, cert) =
        x509_parser::parse_x509_certificate(key.end_entity_cert().ok()?.as_ref()).ok()?;
    let validity = cert.validity();
    Some((
        validity.not_before.to_datetime(),
        validity.not_after.to_datetime(),
    ))
}

/// The wait after a failed attempt, given the wait after the one before (`None` after a
/// success): [`RETRY_FIRST`], doubling, never above [`RETRY_MAX`].
#[must_use]
pub fn next_retry(previous: Option<Duration>) -> Duration {
    match previous {
        None => RETRY_FIRST,
        Some(previous) => previous.saturating_mul(2).clamp(RETRY_FIRST, RETRY_MAX),
    }
}

/// How a log line reads: news, or a problem. Public for the integration tests only.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Problem,
}

/// Where the ACME task's log lines go. Public for the integration tests only.
#[doc(hidden)]
pub type Log = Arc<dyn Fn(LogLevel, &str) + Send + Sync>;

/// The server's log: news on standard output, problems on standard error.
fn server_log() -> Log {
    Arc::new(|level, line| match level {
        LogLevel::Info => println!("{line}"),
        LogLevel::Problem => eprintln!("sharecraft-server: {line}"),
    })
}

/// Gets and renews the certificate of `host` from the authority in `settings`, keeping it in
/// `data_dir`'s [`tls_dir`] and serving it through `resolver`; the progress goes to `status`.
/// `extra_roots` is a PEM file of authorities trusted, besides the system's, for the directory's
/// HTTPS (`SHARECRAFT_ACME_CA`, for tests with a test authority).
///
/// A usable cached certificate is put in `resolver` before this returns. Must be called within
/// a Tokio runtime; the task runs until it is aborted.
pub fn spawn_acme(
    settings: AcmeSettings,
    host: String,
    data_dir: PathBuf,
    resolver: Arc<Resolver>,
    status: Arc<RwLock<HttpsStatus>>,
    extra_roots: Option<PathBuf>,
) -> JoinHandle<()> {
    spawn_acme_with_log(
        settings,
        host,
        data_dir,
        resolver,
        status,
        extra_roots,
        server_log(),
    )
}

/// [`spawn_acme`], logging to `log`. Public for the integration tests only, which read the log.
#[doc(hidden)]
pub fn spawn_acme_with_log(
    settings: AcmeSettings,
    host: String,
    data_dir: PathBuf,
    resolver: Arc<Resolver>,
    status: Arc<RwLock<HttpsStatus>>,
    extra_roots: Option<PathBuf>,
    log: Log,
) -> JoinHandle<()> {
    let dir = tls_dir(&data_dir);
    if let Some(key) = load_cached(&dir, &host, &settings.directory, OffsetDateTime::now_utc()) {
        resolver.cert.set(key);
        write_status(&status).expires = resolver.cert.expiry();
    }
    let authority = directory_host(&settings.directory);
    let client = Client {
        settings,
        host: host.clone(),
        dir,
        challenge: resolver.challenge.clone(),
        connect: Arc::new(move || https_client(extra_roots.as_deref())),
        account: None,
        unsaved: None,
        replaced_unproven: false,
        log: Arc::clone(&log),
    };
    let clock: Clock = Arc::new(OffsetDateTime::now_utc);
    tokio::spawn(run(client, resolver, status, log, clock, authority, host))
}

/// The wall clock; tests give one that follows Tokio's paused time.
type Clock = Arc<dyn Fn() -> OffsetDateTime + Send + Sync>;

/// One attempt to get a certificate.
trait Attempt {
    /// A certificate, or why there is none, in words fit for the log and the Admin centre.
    fn attempt(&mut self) -> impl Future<Output = Result<Arc<CertifiedKey>, String>> + Send;
}

/// The loop of [`spawn_acme`]: waits until the certificate in `resolver` is due for renewal (at
/// once when there is none; see [`renewal_due`], and never sooner than [`renewal_floor`] after a
/// success), asks for one with `attempt`, and after a failure waits [`next_retry`] before asking
/// again.
async fn run<A: Attempt>(
    mut attempt: A,
    resolver: Arc<Resolver>,
    status: Arc<RwLock<HttpsStatus>>,
    log: Log,
    clock: Clock,
    authority: String,
    host: String,
) {
    let mut backoff = None;
    let mut floor: Option<OffsetDateTime> = None;
    loop {
        let now = clock();
        // Never sooner than the floor after a success, even for a certificate whose dates
        // cannot be read.
        if let Some(floor) = floor.filter(|&floor| now < floor) {
            let wait = Duration::try_from(floor - now).unwrap_or(Duration::ZERO);
            tokio::time::sleep(wait.min(RECHECK_EVERY)).await;
            continue;
        }
        if let Some((not_before, not_after)) = resolver.cert.get().as_deref().and_then(validity) {
            let due = renewal_due(not_before, not_after);
            if now < due {
                let wait = Duration::try_from(due - now).unwrap_or(Duration::ZERO);
                tokio::time::sleep(wait.min(RECHECK_EVERY)).await;
                continue;
            }
        }
        log(
            LogLevel::Info,
            &format!("HTTPS: asking {authority} for a certificate for {host}"),
        );
        write_status(&status).last_attempt = Some(now);
        let outcome = attempt.attempt().await;
        resolver.challenge.clear();
        match outcome {
            Ok(key) => {
                floor = Some(match validity(&key) {
                    Some((not_before, not_after)) => renewal_floor(clock(), not_before, not_after),
                    None => renewal_floor(clock(), now, now),
                });
                resolver.cert.set(key);
                let expiry = resolver.cert.expiry();
                {
                    let mut status = write_status(&status);
                    status.expires = expiry;
                    status.last_error = None;
                }
                backoff = None;
                let until = expiry.map_or_else(|| "an unknown date".to_owned(), describe_date);
                log(
                    LogLevel::Info,
                    &format!("HTTPS: certificate for {host} valid until {until}"),
                );
            }
            Err(reason) => {
                let wait = next_retry(backoff);
                backoff = Some(wait);
                log(
                    LogLevel::Problem,
                    &format!(
                        "HTTPS: certificate request failed: {reason}; trying again in {}",
                        describe_duration(wait)
                    ),
                );
                write_status(&status).last_error = Some(reason);
                tokio::time::sleep(wait).await;
            }
        }
    }
}

fn write_status(status: &RwLock<HttpsStatus>) -> std::sync::RwLockWriteGuard<'_, HttpsStatus> {
    status.write().unwrap_or_else(PoisonError::into_inner)
}

/// `2027-03-01 12:00 UTC`.
fn describe_date(date: OffsetDateTime) -> String {
    let date = date.to_offset(time::UtcOffset::UTC);
    format!(
        "{}-{:02}-{:02} {:02}:{:02} UTC",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute()
    )
}

/// `5 minutes`, `1 hour`, `2 hours 30 minutes`.
fn describe_duration(wait: Duration) -> String {
    let minutes = wait.as_secs().div_ceil(60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let unit = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    match (hours, minutes) {
        (0, m) => unit(m, "minute", "minutes"),
        (h, 0) => unit(h, "hour", "hours"),
        (h, m) => format!(
            "{} {}",
            unit(h, "hour", "hours"),
            unit(m, "minute", "minutes")
        ),
    }
}

/// The DNS name (or IP address) of the public host `host` (`PublicUrl::host`), without its
/// `:port`.
#[must_use]
pub fn certificate_host(host: &str) -> String {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest).to_owned();
    }
    match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            name.to_owned()
        }
        _ => host.to_owned(),
    }
}

/// What to warn about at start for the public host `host` (`PublicUrl::host`, with any
/// `:port`), the directory `directory` and the port `listening` the server listens on: a port
/// other than 443 in the address or listened on, which the challenge is not checked on, and an IP
/// address with Let's Encrypt.
#[must_use]
pub fn start_warnings(host: &str, directory: &str, listening: u16) -> Vec<String> {
    let mut warnings = Vec::new();
    let name = certificate_host(host);
    let port = match host.strip_prefix('[') {
        Some(rest) => rest.split_once("]:").map(|(_, port)| port),
        None => host.rsplit_once(':').map(|(_, port)| port),
    };
    if let Some(port) = port
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|&port| port != 443)
    {
        warnings.push(format!(
            "HTTPS: Let's Encrypt checks port 443; SHARECRAFT_PUBLIC_URL uses port {port}, so \
             port 443 must also reach this server"
        ));
    }
    if listening != 443 {
        warnings.push(format!(
            "HTTPS: Let's Encrypt checks port 443; this server listens on port {listening}, so \
             port 443 must be forwarded to it"
        ));
    }
    if name.parse::<IpAddr>().is_ok() && crate::config::is_lets_encrypt(directory) {
        warnings.push(
            "HTTPS: Let's Encrypt issues certificates for IP addresses only through its \
             short-lived profile, which ShareCraft does not request; give SHARECRAFT_PUBLIC_URL \
             a DNS name"
                .to_owned(),
        );
    }
    warnings
}

/// Checks that `<data>/tls` (made if missing) and every file in it can be read by no one but
/// the service account, administrators and the user running this: they hold the certificate's
/// private key and the ACME account key. Messages name the folder or file and who else can
/// read it, never the contents.
///
/// # Errors
/// If others can read the folder or a file in it, or that cannot be found out.
pub fn check_tls_dir(data_dir: &Path) -> Result<(), String> {
    let dir = tls_dir(data_dir);
    let unreadable = |path: &Path, e: std::io::Error| {
        format!("cannot check who may read {}: {}", path.display(), e.kind())
    };
    private_dir(&dir).map_err(|e| unreadable(&dir, e))?;
    let mut paths = vec![dir.clone()];
    for entry in std::fs::read_dir(&dir).map_err(|e| unreadable(&dir, e))? {
        paths.push(entry.map_err(|e| unreadable(&dir, e))?.path());
    }
    for path in paths {
        if let Some(who) =
            crate::settings_file::other_reader(&path).map_err(|e| unreadable(&path, e))?
        {
            return Err(format!(
                "{} can be read by {who}: it holds the HTTPS private key and the ACME account \
                 key, so only the service account and administrators may read it",
                path.display()
            ));
        }
    }
    Ok(())
}

/// The host of the directory address `directory` for the log, as the settings read it (the
/// whole address if it cannot be read, which the settings refuse).
fn directory_host(directory: &str) -> String {
    crate::config::directory_host(directory).unwrap_or_else(|| directory.to_owned())
}

/// What `account.json` holds.
#[derive(Deserialize, Serialize)]
struct StoredAccount {
    /// The directory the account belongs to: a different setting makes a new account.
    directory: String,
    /// The account's address and key. Never logged.
    credentials: AccountCredentials,
}

/// The directory `account.json` belongs to, without reading its key.
#[derive(Deserialize)]
struct StoredDirectory {
    directory: String,
}

/// The certificate cached in `dir`, if it can be served for `host` at `now`: it belongs to the
/// account of `directory`, its key matches, it names `host` and it has not expired.
fn load_cached(
    dir: &Path,
    host: &str,
    directory: &str,
    now: OffsetDateTime,
) -> Option<Arc<CertifiedKey>> {
    let account = std::fs::read(dir.join(ACCOUNT_FILE)).ok()?;
    let stored: StoredDirectory = serde_json::from_slice(&account).ok()?;
    if stored.directory != directory {
        return None;
    }
    let key = tls::load_files(&dir.join(CERT_FILE), &dir.join(KEY_FILE)).ok()?;
    let leaf = key.cert.first()?;
    let (_, cert) = x509_parser::parse_x509_certificate(leaf.as_ref()).ok()?;
    let expiry = cert.validity().not_after.to_datetime();
    (expiry > now && names(&cert, host)).then_some(key)
}

/// Whether the certificate `cert` is for `host`.
fn names(cert: &x509_parser::certificate::X509Certificate<'_>, host: &str) -> bool {
    use x509_parser::extensions::GeneralName;
    let Ok(Some(san)) = cert.subject_alternative_name() else {
        return false;
    };
    let ip = host.parse::<IpAddr>().ok();
    san.value.general_names.iter().any(|name| match name {
        GeneralName::DNSName(dns) => dns.eq_ignore_ascii_case(host),
        GeneralName::IPAddress(bytes) => match (ip, bytes.len()) {
            (Some(IpAddr::V4(v4)), 4) => v4.octets().as_slice() == *bytes,
            (Some(IpAddr::V6(v6)), 16) => v6.octets().as_slice() == *bytes,
            _ => false,
        },
        _ => false,
    })
}

/// Makes `dir` if needed; on Unix only its owner may open it. (On Windows it inherits the data
/// folder's permissions, which the installer narrows.)
fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes `bytes` to `dir/name` through a temporary file renamed into place, so the file is
/// whole or as it was; on Unix only its owner may read it.
fn write_private(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    private_dir(dir)?;
    let temporary = dir.join(format!("{name}.tmp"));
    // A temporary file left by a crash would keep its old permissions: start afresh.
    match std::fs::remove_file(&temporary) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, dir.join(name))
}

/// Saves `account` (the JSON of a [`StoredAccount`]) as `account.json` in `dir`.
///
/// When it replaces an account of the same authority, the old file is kept as
/// `account.json.old` and the cached certificate stays. Otherwise the cached certificate and key
/// are removed first: they came from another authority, and a cache is only trusted for the
/// authority `account.json` names. Nothing is saved if either step fails.
fn save_new_account(dir: &Path, account: &[u8]) -> std::io::Result<()> {
    let authority = |json: &[u8]| {
        serde_json::from_slice::<StoredDirectory>(json)
            .ok()
            .map(|stored| stored.directory)
    };
    let replaced = std::fs::read(dir.join(ACCOUNT_FILE))
        .ok()
        .filter(|old| authority(old).is_some_and(|old| Some(old) == authority(account)));
    if let Some(old) = replaced {
        // A copy, so `account.json` is there whole at every moment.
        write_private(dir, OLD_ACCOUNT_FILE, &old)?;
    } else {
        for name in [CERT_FILE, KEY_FILE] {
            match std::fs::remove_file(dir.join(name)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
    }
    write_private(dir, ACCOUNT_FILE, account)
}

/// Saves the new account `stored` with [`save_new_account`], or says in words which file could
/// not be changed (never what it holds).
fn store_account(dir: &Path, stored: &StoredAccount) -> Result<(), String> {
    let json = serde_json::to_vec(stored)
        .map_err(|e| format!("cannot save the ACME account: {}", reason(&e)))?;
    save_new_account(dir, &json).map_err(|e| {
        format!(
            "cannot save the ACME account in {}: {}",
            dir.display(),
            e.kind()
        )
    })
}

/// An error and its causes, as one line.
fn reason(error: &(dyn StdError + 'static)) -> String {
    let mut line = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !line.contains(&text) {
            line.push_str(": ");
            line.push_str(&text);
        }
        source = cause.source();
    }
    line
}

/// Whether the authority's refusal of an order means the account is no longer usable.
fn account_gone(error: &instant_acme::Error) -> bool {
    matches!(error, instant_acme::Error::Api(problem) if matches!(
        problem.r#type.as_deref(),
        Some(
            "urn:ietf:params:acme:error:accountDoesNotExist"
                | "urn:ietf:params:acme:error:unauthorized"
        )
    ))
}

/// The ACME client of one server: its settings, and its account once known.
struct Client {
    settings: AcmeSettings,
    host: String,
    dir: PathBuf,
    challenge: tls::ChallengeSlot,
    connect: Connect,
    account: Option<Account>,
    /// An account made but not yet saved.
    unsaved: Option<(Account, StoredAccount)>,
    /// A refused account was replaced and no order has been accepted since: the replacement is
    /// not replaced in turn, or an authority refusing every order would get a new account each
    /// attempt.
    replaced_unproven: bool,
    log: Log,
}

/// Makes the HTTP client for the authority; tests give one that stands in for the directory.
type Connect = Arc<dyn Fn() -> Result<Box<dyn HttpClient>, String> + Send + Sync>;

/// The HTTP client for the authority: the system's TLS, HTTPS only, every request
/// time-limited, and the authorities in `extra_roots` trusted as well.
fn https_client(extra_roots: Option<&Path>) -> Result<Box<dyn HttpClient>, String> {
    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(REQUEST_TIMEOUT);
    if let Some(path) = extra_roots {
        let pem = std::fs::read(path)
            .map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
        let roots = reqwest::Certificate::from_pem_bundle(&pem)
            .map_err(|_| format!("{} is not a PEM certificate file", path.display()))?;
        builder = builder.tls_certs_merge(roots);
    }
    let client = builder
        .build()
        .map_err(|e| format!("cannot set up HTTPS to the authority: {}", reason(&e)))?;
    Ok(Box::new(Http(client)))
}

impl Attempt for Client {
    async fn attempt(&mut self) -> Result<Arc<CertifiedKey>, String> {
        let result = self.obtain().await;
        self.challenge.clear();
        result
    }
}

impl Client {
    /// The account: the one in use, the one made earlier and not yet saved, the one saved for
    /// this directory, or a new one. The flag says it was made by this call.
    async fn account(&mut self) -> Result<(Account, bool), String> {
        if let Some(account) = &self.account {
            return Ok((account.clone(), false));
        }
        if let Some((account, stored)) = self.unsaved.take() {
            return Ok((self.keep_account(account, stored)?, false));
        }
        let directory = &self.settings.directory;
        let path = self.dir.join(ACCOUNT_FILE);
        let saved = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<StoredAccount>(&bytes).ok())
            .filter(|stored| stored.directory == *directory);
        let Some(stored) = saved else {
            return Ok((self.make_account().await?, true));
        };
        let account = Account::builder_with_http((self.connect)()?)
            .from_credentials(stored.credentials)
            .await
            .map_err(|e| format!("cannot use the saved ACME account: {}", reason(&e)))?;
        self.account = Some(account.clone());
        Ok((account, false))
    }

    /// Makes a new account, saves it and puts it in use.
    async fn make_account(&mut self) -> Result<Account, String> {
        let directory = self.settings.directory.clone();
        let contact = self.settings.email.as_ref().map(|e| format!("mailto:{e}"));
        let contacts: Vec<&str> = contact.iter().map(String::as_str).collect();
        let (account, credentials) = Account::builder_with_http((self.connect)()?)
            .create(
                &NewAccount {
                    contact: &contacts,
                    terms_of_service_agreed: true,
                    only_return_existing: false,
                },
                directory.clone(),
                None,
            )
            .await
            .map_err(|e| format!("cannot make an ACME account: {}", reason(&e)))?;
        let stored = StoredAccount {
            directory,
            credentials,
        };
        self.keep_account(account, stored)
    }

    /// Saves a new account and puts it in use; one that cannot be saved is kept for the next
    /// attempt. Nothing is ordered on an account that is not saved: the new authority's
    /// certificate could otherwise be cached under the old authority's account.
    fn keep_account(&mut self, account: Account, stored: StoredAccount) -> Result<Account, String> {
        if let Err(e) = store_account(&self.dir, &stored) {
            self.unsaved = Some((account, stored));
            return Err(e);
        }
        self.account = Some(account.clone());
        Ok(account)
    }

    /// Orders a certificate for the host, answers its TLS-ALPN-01 challenge, and finalises it
    /// with a fresh ECDSA P-256 key; saves the certificate and key.
    async fn obtain(&mut self) -> Result<Arc<CertifiedKey>, String> {
        let (account, made_now) = self.account().await?;
        let identifiers = [match self.host.parse::<IpAddr>() {
            Ok(ip) => Identifier::Ip(ip),
            Err(_) => Identifier::Dns(self.host.clone()),
        }];
        let request = NewOrder::new(&identifiers);
        let placed = match account.new_order(&request).await {
            // Once: the replacement's order is not looked at again. An account made just now
            // is not replaced, or each attempt would make two; nor is a replacement before an
            // order on it has been accepted.
            Err(e) if !made_now && !self.replaced_unproven && account_gone(&e) => {
                (self.log)(
                    LogLevel::Problem,
                    "HTTPS: the Let's Encrypt account was refused; making a new one",
                );
                self.account = None;
                self.replaced_unproven = true;
                self.make_account().await?.new_order(&request).await
            }
            placed => placed,
        };
        let mut order = placed.map_err(|e| format!("cannot place the order: {}", reason(&e)))?;
        self.replaced_unproven = false;
        let mut authorizations = order.authorizations();
        while let Some(authorization) = authorizations.next().await {
            let mut authorization = authorization
                .map_err(|e| format!("cannot read the authorization: {}", reason(&e)))?;
            match authorization.status {
                AuthorizationStatus::Pending => {}
                AuthorizationStatus::Valid => continue,
                other => return Err(format!("the authorization is {other:?}")),
            }
            let mut challenge = authorization
                .challenge(ChallengeType::TlsAlpn01)
                .ok_or("the authority offers no tls-alpn-01 challenge")?;
            let digest = challenge.key_authorization().digest();
            self.challenge
                .set(challenge_certificate(&self.host, digest.as_ref())?);
            challenge
                .set_ready()
                .await
                .map_err(|e| format!("cannot start the challenge: {}", reason(&e)))?;
        }
        let status = order
            .poll_ready(&POLL)
            .await
            .map_err(|e| format!("the challenge was not passed: {}", reason(&e)))?;
        if status != OrderStatus::Ready {
            return Err(format!("the order is {status:?} after the challenge"));
        }
        self.challenge.clear();

        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .map_err(|e| format!("cannot make a key: {e}"))?;
        let mut params = rcgen::CertificateParams::new(vec![self.host.clone()])
            .map_err(|e| format!("cannot make the certificate request: {e}"))?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        let csr = params
            .serialize_request(&key)
            .map_err(|e| format!("cannot make the certificate request: {e}"))?;
        order
            .finalize_csr(csr.der())
            .await
            .map_err(|e| format!("cannot finalise the order: {}", reason(&e)))?;
        let chain = order
            .poll_certificate(&POLL)
            .await
            .map_err(|e| format!("cannot fetch the certificate: {}", reason(&e)))?;
        let key_pem = key.serialize_pem();
        let cert_path = self.dir.join(CERT_FILE);
        let key_path = self.dir.join(KEY_FILE);
        let certified = tls::from_pem(chain.as_bytes(), key_pem.as_bytes(), &cert_path, &key_path)
            .map_err(|e| format!("the authority's certificate cannot be used: {e}"))?;
        let readable = certified
            .end_entity_cert()
            .ok()
            .and_then(|der| x509_parser::parse_x509_certificate(der.as_ref()).ok())
            .is_some();
        if !readable {
            return Err("the authority's certificate has no readable expiry date".to_owned());
        }
        // The key first: a cached certificate whose key does not match is not used.
        let saved = write_private(&self.dir, KEY_FILE, key_pem.as_bytes())
            .and_then(|()| write_private(&self.dir, CERT_FILE, chain.as_bytes()));
        if let Err(e) = saved {
            (self.log)(
                LogLevel::Problem,
                &format!(
                    "HTTPS: cannot save the certificate in {}: {}",
                    self.dir.display(),
                    e.kind()
                ),
            );
        }
        Ok(certified)
    }
}

/// The TLS-ALPN-01 certificate for `host` (RFC 8737): self-signed, naming only `host`, with the
/// critical `acmeIdentifier` extension holding `digest`.
fn challenge_certificate(host: &str, digest: &[u8]) -> Result<Arc<CertifiedKey>, String> {
    let failed = |e: &dyn std::fmt::Display| format!("cannot make the challenge certificate: {e}");
    let key =
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| failed(&e))?;
    let mut params =
        rcgen::CertificateParams::new(vec![host.to_owned()]).map_err(|e| failed(&e))?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.custom_extensions = vec![rcgen::CustomExtension::new_acme_identifier(digest)];
    let cert = params.self_signed(&key).map_err(|e| failed(&e))?;
    let private = rustls_pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into());
    // Not `CertifiedKey::from_der`: its check that the key matches parses the certificate with
    // webpki, which refuses the critical acmeIdentifier extension. The key was made just above.
    let signing = tls::provider()
        .key_provider
        .load_private_key(private)
        .map_err(|e| failed(&e))?;
    Ok(Arc::new(CertifiedKey::new(
        vec![cert.der().clone()],
        signing,
    )))
}

/// instant-acme's requests sent with reqwest.
struct Http(reqwest::Client);

impl HttpClient for Http {
    fn request(
        &self,
        request: axum::http::Request<BodyWrapper<Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>> {
        let client = self.0.clone();
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            let request = axum::http::Request::from_parts(parts, reqwest::Body::wrap(body));
            let request = reqwest::Request::try_from(request)
                .map_err(|e| instant_acme::Error::Other(Box::new(e)))?;
            let response = client
                .execute(request)
                .await
                .map_err(|e| instant_acme::Error::Other(Box::new(e)))?;
            Ok(BytesResponse::from(
                axum::http::Response::<reqwest::Body>::from(response),
            ))
        })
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
    use std::sync::Mutex;

    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    const MINUTE: Duration = Duration::from_secs(60);

    /// Midnight UTC at the start of year-month-date.
    fn day(year: i32, month: u8, date: u8) -> OffsetDateTime {
        time::Date::from_calendar_date(year, time::Month::try_from(month).unwrap(), date)
            .unwrap()
            .midnight()
            .assume_utc()
    }

    #[test]
    fn renewal_starts_thirty_days_before_expiry() {
        let expiry = day(2027, 3, 1);
        assert_eq!(renew_at(expiry), day(2027, 1, 30));
    }

    #[test]
    fn retries_double_from_five_minutes_up_to_six_hours() {
        let mut wait = next_retry(None);
        assert_eq!(wait, 5 * MINUTE);
        let mut seen = vec![wait];
        for _ in 0..20 {
            wait = next_retry(Some(wait));
            seen.push(wait);
            assert!(wait <= RETRY_MAX, "{wait:?}");
        }
        assert_eq!(seen[1], 10 * MINUTE);
        assert_eq!(seen[2], 20 * MINUTE);
        assert_eq!(seen[3], 40 * MINUTE);
        assert_eq!(seen[4], 80 * MINUTE);
        assert_eq!(seen[5], 160 * MINUTE);
        assert_eq!(seen[6], 320 * MINUTE);
        assert_eq!(seen[7], RETRY_MAX);
        assert_eq!(*seen.last().unwrap(), RETRY_MAX);
        assert_eq!(next_retry(Some(Duration::MAX)), RETRY_MAX);
    }

    #[test]
    fn durations_and_dates_read_plainly() {
        assert_eq!(describe_duration(5 * MINUTE), "5 minutes");
        assert_eq!(describe_duration(60 * MINUTE), "1 hour");
        assert_eq!(describe_duration(160 * MINUTE), "2 hours 40 minutes");
        assert_eq!(describe_duration(RETRY_MAX), "6 hours");
        assert_eq!(describe_duration(MINUTE), "1 minute");
        assert_eq!(describe_date(day(2027, 3, 1)), "2027-03-01 00:00 UTC");
        assert_eq!(
            directory_host(crate::config::LETS_ENCRYPT_DIRECTORY),
            "acme-v02.api.letsencrypt.org"
        );
    }

    /// The log lines written.
    type Lines = Arc<Mutex<Vec<(LogLevel, String)>>>;

    /// The log lines written, for checking.
    fn collecting_log() -> (Log, Lines) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let log: Log = Arc::new(move |level, line| {
            sink.lock().unwrap().push((level, line.to_owned()));
        });
        (log, lines)
    }

    /// A certificate and key for `host` expiring `life` from now, saved in `dir` as if got from
    /// the authority at `directory`.
    fn cache(dir: &Path, host: &str, directory: &str, life: Duration) {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![host.to_owned()]).unwrap();
        // A 90-day certificate, as Let's Encrypt issues.
        params.not_after = OffsetDateTime::now_utc() + life;
        params.not_before = params.not_after - time::Duration::days(90);
        let cert = params.self_signed(&key).unwrap();
        write_private(dir, CERT_FILE, cert.pem().as_bytes()).unwrap();
        write_private(dir, KEY_FILE, key.serialize_pem().as_bytes()).unwrap();
        let account = serde_json::json!({ "directory": directory });
        write_private(dir, ACCOUNT_FILE, account.to_string().as_bytes()).unwrap();
    }

    /// An `https://` directory on a loopback port nothing listens on.
    fn closed_directory() -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("https://127.0.0.1:{port}/dir")
    }

    struct Started {
        resolver: Arc<Resolver>,
        status: Arc<RwLock<HttpsStatus>>,
        lines: Lines,
        task: JoinHandle<()>,
    }

    fn start(data: &Path, directory: &str) -> Started {
        let resolver = Arc::new(Resolver::new());
        let status = Arc::new(RwLock::new(HttpsStatus::new("acme")));
        let (log, lines) = collecting_log();
        let task = spawn_acme_with_log(
            AcmeSettings {
                email: None,
                directory: directory.to_owned(),
            },
            "share.example.com".to_owned(),
            data.to_owned(),
            Arc::clone(&resolver),
            Arc::clone(&status),
            None,
            log,
        );
        Started {
            resolver,
            status,
            lines,
            task,
        }
    }

    // Forty days left: the cached certificate is served at once and nothing is ordered.
    #[tokio::test]
    async fn a_cached_certificate_far_from_expiry_is_used_without_an_order() {
        let data = tempfile::tempdir().unwrap();
        let directory = closed_directory();
        cache(
            &tls_dir(data.path()),
            "share.example.com",
            &directory,
            40 * DAY,
        );
        let started = start(data.path(), &directory);
        assert!(started.resolver.cert.get().is_some());
        let expires = started.status.read().unwrap().expires.unwrap();
        assert!(expires > OffsetDateTime::now_utc() + 39 * DAY);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(started.lines.lock().unwrap().is_empty());
        assert_eq!(started.status.read().unwrap().last_attempt, None);
        started.task.abort();
    }

    // Twenty days left: the cached certificate is served at once and renewed straight away.
    #[tokio::test]
    async fn a_cached_certificate_near_expiry_is_used_and_renewed_at_once() {
        let data = tempfile::tempdir().unwrap();
        let directory = closed_directory();
        cache(
            &tls_dir(data.path()),
            "share.example.com",
            &directory,
            20 * DAY,
        );
        let started = start(data.path(), &directory);
        assert!(started.resolver.cert.get().is_some());
        let asked = format!(
            "HTTPS: asking {} for a certificate for share.example.com",
            directory_host(&directory)
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while started.status.read().unwrap().last_attempt.is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(started.lines.lock().unwrap()[0], (LogLevel::Info, asked));
        // The old certificate is still served while the renewal goes on.
        assert!(started.resolver.cert.get().is_some());
        started.task.abort();
    }

    // A cache made for another authority, another host, or out of date is not served.
    #[tokio::test]
    async fn an_unsuitable_cache_is_not_served() {
        let now = OffsetDateTime::now_utc();
        for (host, directory, life) in [
            ("share.example.com", "https://other.example/dir", 40 * DAY),
            ("other.example.com", "https://acme.example/dir", 40 * DAY),
            (
                "share.example.com",
                "https://acme.example/dir",
                Duration::ZERO,
            ),
        ] {
            let data = tempfile::tempdir().unwrap();
            let dir = tls_dir(data.path());
            cache(&dir, host, directory, life);
            assert!(
                load_cached(
                    &dir,
                    "share.example.com",
                    "https://acme.example/dir",
                    now + MINUTE
                )
                .is_none(),
                "{host} {directory} {life:?}"
            );
        }
        let data = tempfile::tempdir().unwrap();
        assert!(load_cached(&tls_dir(data.path()), "share.example.com", "x", now).is_none());
    }

    /// Fails `failures` times, then gives what `issue` makes, noting the time of each attempt.
    struct Scripted {
        failures: usize,
        issue: Box<dyn FnMut() -> Arc<CertifiedKey> + Send>,
        at: Arc<Mutex<Vec<tokio::time::Instant>>>,
    }

    impl Attempt for Scripted {
        async fn attempt(&mut self) -> Result<Arc<CertifiedKey>, String> {
            self.at.lock().unwrap().push(tokio::time::Instant::now());
            if self.failures == 0 {
                return Ok((self.issue)());
            }
            self.failures -= 1;
            Err("connection refused".to_owned())
        }
    }

    // Each failure is logged once with the wait, shown in the status, and retried after 5, 10
    // and 20 minutes; a success clears the error and logs the expiry.
    #[tokio::test(start_paused = true)]
    async fn failures_are_logged_shown_and_retried_with_backoff() {
        let resolver = Arc::new(Resolver::new());
        let status = Arc::new(RwLock::new(HttpsStatus::new("acme")));
        let (log, lines) = collecting_log();
        let at = Arc::new(Mutex::new(Vec::new()));
        let certificate = tls::test_pki::self_signed("share.example.com");
        let task = tokio::spawn(run(
            Scripted {
                failures: 3,
                issue: Box::new(move || Arc::clone(&certificate)),
                at: Arc::clone(&at),
            },
            Arc::clone(&resolver),
            Arc::clone(&status),
            log,
            paused_clock(),
            "acme.example".to_owned(),
            "share.example.com".to_owned(),
        ));
        let start = tokio::time::Instant::now();
        // The first attempt fails and the error is shown; nothing is served meanwhile.
        while status.read().unwrap().last_error.is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            status.read().unwrap().last_error.as_deref(),
            Some("connection refused")
        );
        assert!(status.read().unwrap().last_attempt.is_some());
        assert!(resolver.cert.get().is_none());
        while resolver.cert.get().is_none() {
            tokio::time::sleep(MINUTE).await;
        }
        let at: Vec<Duration> = at.lock().unwrap().iter().map(|t| *t - start).collect();
        assert_eq!(at.len(), 4);
        assert_eq!(at[1] - at[0], 5 * MINUTE);
        assert_eq!(at[2] - at[1], 10 * MINUTE);
        assert_eq!(at[3] - at[2], 20 * MINUTE);
        let lines = lines.lock().unwrap().clone();
        let asked = "HTTPS: asking acme.example for a certificate for share.example.com";
        let failed = |wait| {
            (
                LogLevel::Problem,
                format!(
                    "HTTPS: certificate request failed: connection refused; trying again in {wait}"
                ),
            )
        };
        assert_eq!(
            lines,
            vec![
                (LogLevel::Info, asked.to_owned()),
                failed("5 minutes"),
                (LogLevel::Info, asked.to_owned()),
                failed("10 minutes"),
                (LogLevel::Info, asked.to_owned()),
                failed("20 minutes"),
                (LogLevel::Info, asked.to_owned()),
                (
                    LogLevel::Info,
                    "HTTPS: certificate for share.example.com valid until 4096-01-01 00:00 UTC"
                        .to_owned()
                ),
            ]
        );
        let shown = status.read().unwrap().clone();
        assert_eq!(shown.last_error, None);
        assert_eq!(shown.expires, resolver.cert.expiry());
        task.abort();
    }

    // The challenge certificate names only the host and carries the critical acmeIdentifier
    // extension (id-pe-acmeIdentifier, 1.3.6.1.5.5.7.1.31) with the digest.
    #[test]
    fn the_challenge_certificate_follows_rfc_8737() {
        let digest = [7u8; 32];
        let key = challenge_certificate("share.example.com", &digest).unwrap();
        let (_, cert) = x509_parser::parse_x509_certificate(key.cert[0].as_ref()).unwrap();
        assert!(names(&cert, "share.example.com"));
        let san = cert.subject_alternative_name().unwrap().unwrap();
        assert_eq!(san.value.general_names.len(), 1);
        let acme = cert
            .extensions()
            .iter()
            .find(|e| e.oid.to_id_string() == "1.3.6.1.5.5.7.1.31")
            .unwrap();
        assert!(acme.critical);
        // DER OCTET STRING of 32 bytes.
        assert_eq!(&acme.value[..2], &[0x04, 32]);
        assert_eq!(&acme.value[2..], &digest);
    }

    /// A wall clock that moves with Tokio's (paused) time.
    fn paused_clock() -> Clock {
        let wall = OffsetDateTime::now_utc();
        let start = tokio::time::Instant::now();
        Arc::new(move || wall + (tokio::time::Instant::now() - start))
    }

    /// A self-signed certificate for share.example.com valid from `not_before` to `not_after`.
    fn valid(not_before: OffsetDateTime, not_after: OffsetDateTime) -> Arc<CertifiedKey> {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params =
            rcgen::CertificateParams::new(vec!["share.example.com".to_owned()]).unwrap();
        params.not_before = not_before;
        params.not_after = not_after;
        let cert = params.self_signed(&key).unwrap();
        tls::from_pem(
            cert.pem().as_bytes(),
            key.serialize_pem().as_bytes(),
            Path::new("cert.pem"),
            Path::new("key.pem"),
        )
        .unwrap()
    }

    #[test]
    fn renewal_is_due_half_the_lifetime_before_expiry_at_most_thirty_days() {
        let start = day(2027, 1, 1);
        // Let's Encrypt's 90 days: 30 days before.
        assert_eq!(renewal_due(start, start + 90 * DAY), start + 60 * DAY);
        // Let's Encrypt's 64 days: still 30 days before.
        let end = start + 64 * DAY;
        assert_eq!(renewal_due(start, end), end - 30 * DAY);
        // 45 days: 22.5 days before.
        let end = start + 45 * DAY;
        assert_eq!(renewal_due(start, end), end - 22 * DAY - 12 * 60 * MINUTE);
        // Six days: three days before.
        assert_eq!(renewal_due(start, start + 6 * DAY), start + 3 * DAY);
        // A year: still 30 days before.
        assert_eq!(renewal_due(start, start + 365 * DAY), start + 335 * DAY);
        // No lifetime: due at once (the floor after a success keeps it from looping).
        assert_eq!(renewal_due(start, start), start);
        assert_eq!(renewal_due(start + DAY, start), start);
        assert_eq!(renewal_floor(start, start, start), start + 5 * MINUTE);
        assert_eq!(
            renewal_floor(start, start, start + 6 * DAY),
            start + 3 * DAY
        );
    }

    /// Runs `run` with a [`Scripted`] that issues what `issue` makes from the paused clock, for
    /// `span` of Tokio time, and returns the times of the attempts from the start.
    async fn attempts_over(
        span: Duration,
        mut issue: impl FnMut(OffsetDateTime) -> Arc<CertifiedKey> + Send + 'static,
    ) -> Vec<Duration> {
        let clock = paused_clock();
        let at = Arc::new(Mutex::new(Vec::new()));
        let (log, _lines) = collecting_log();
        let now = Arc::clone(&clock);
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(run(
            Scripted {
                failures: 0,
                issue: Box::new(move || issue(now())),
                at: Arc::clone(&at),
            },
            Arc::new(Resolver::new()),
            Arc::new(RwLock::new(HttpsStatus::new("acme"))),
            log,
            clock,
            "acme.example".to_owned(),
            "share.example.com".to_owned(),
        ));
        tokio::time::sleep(span).await;
        task.abort();
        at.lock().unwrap().iter().map(|t| *t - start).collect()
    }

    // A six-day certificate is renewed three days before it expires: one order per three days,
    // not one after another.
    #[tokio::test(start_paused = true)]
    async fn a_short_lived_certificate_is_renewed_once_per_period() {
        let at = attempts_over(10 * DAY, |now| valid(now, now + 6 * DAY)).await;
        assert_eq!(at.len(), 4, "{at:?}");
        for pair in at.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap.abs_diff(3 * DAY) <= Duration::from_secs(2),
                "{gap:?} between orders"
            );
        }
    }

    // A 64-day certificate (Let's Encrypt's coming default) is renewed 30 days before it
    // expires: 34 days after it is got.
    #[tokio::test(start_paused = true)]
    async fn a_64_day_certificate_is_renewed_30_days_before_expiry() {
        let at = attempts_over(40 * DAY, |now| valid(now, now + 64 * DAY)).await;
        assert_eq!(at.len(), 2, "{at:?}");
        let gap = at[1] - at[0];
        assert!(gap.abs_diff(34 * DAY) <= Duration::from_secs(2), "{gap:?}");
    }

    // A certificate whose dates cannot be read is not ordered again at once after a success:
    // the floor after a success holds.
    #[tokio::test(start_paused = true)]
    async fn a_certificate_with_unreadable_dates_does_not_loop() {
        let at = attempts_over(60 * MINUTE, |_| {
            let mut key = (*tls::test_pki::self_signed("share.example.com")).clone();
            key.cert = vec![rustls::pki_types::CertificateDer::from(vec![0_u8; 4])];
            Arc::new(key)
        })
        .await;
        assert!(at.len() <= 13, "{} orders in an hour", at.len());
        for pair in at.windows(2) {
            assert!(pair[1] - pair[0] >= 5 * MINUTE, "{at:?}");
        }
    }

    // When the new account cannot be saved, nothing is written and the attempt fails, so no
    // certificate is ordered on it. (Here cert.pem is a folder, which cannot be removed as a
    // file.)
    #[test]
    fn an_account_that_cannot_be_saved_stops_the_attempt() {
        let data = tempfile::tempdir().unwrap();
        let dir = tls_dir(data.path());
        std::fs::create_dir_all(dir.join(CERT_FILE)).unwrap();
        let stored = StoredAccount {
            directory: "https://acme.example/dir".to_owned(),
            credentials: serde_json::from_value(serde_json::json!({
                "id": "https://acme.example/acct/1",
                "key_pkcs8": "AA",
                "directory": "https://acme.example/dir"
            }))
            .unwrap(),
        };
        let err = store_account(&dir, &stored).unwrap_err();
        assert!(err.contains(&dir.display().to_string()), "{err}");
        assert!(!dir.join(ACCOUNT_FILE).exists());
    }

    /// What a stand-in ACME directory has seen and how it answers.
    #[derive(Default)]
    struct Authority {
        /// The new-account calls.
        accounts_made: usize,
        /// The account of each new-order call.
        ordered_by: Vec<String>,
        /// Accounts refused as gone ...
        gone: Vec<String>,
        /// ... or every account.
        refuses_all: bool,
    }

    const CA: &str = "https://ca.test";

    /// An ACME directory in memory. It accepts orders but fails at their authorization, so
    /// "cannot read the authorization" means the order was placed.
    struct StandIn(Arc<Mutex<Authority>>);

    impl HttpClient for StandIn {
        fn request(
            &self,
            request: axum::http::Request<BodyWrapper<Bytes>>,
        ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>>
        {
            use axum::body::{Body, to_bytes};
            use base64::Engine as _;
            let authority = Arc::clone(&self.0);
            Box::pin(async move {
                let (parts, body) = request.into_parts();
                let body = to_bytes(Body::new(body), usize::MAX).await.unwrap();
                // The account that signed the request.
                let signer = || {
                    let jws: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let protected = base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(jws["protected"].as_str().unwrap())
                        .unwrap();
                    let protected: serde_json::Value = serde_json::from_slice(&protected).unwrap();
                    protected["kid"].as_str().unwrap().to_owned()
                };
                let mut authority = authority.lock().unwrap();
                let (status, location, answer) = match parts.uri.path() {
                    "/dir" => (
                        200,
                        None,
                        serde_json::json!({
                            "newNonce": format!("{CA}/nonce"),
                            "newAccount": format!("{CA}/new-account"),
                            "newOrder": format!("{CA}/new-order"),
                        }),
                    ),
                    "/nonce" => (200, None, serde_json::json!({})),
                    "/new-account" => {
                        authority.accounts_made += 1;
                        let url = format!("{CA}/acct/{}", authority.accounts_made);
                        (201, Some(url), serde_json::json!({ "status": "valid" }))
                    }
                    "/new-order" => {
                        let account = signer();
                        authority.ordered_by.push(account.clone());
                        if authority.refuses_all || authority.gone.contains(&account) {
                            let problem = "urn:ietf:params:acme:error:unauthorized";
                            (401, None, serde_json::json!({ "type": problem }))
                        } else {
                            let order = serde_json::json!({
                                "status": "pending",
                                "authorizations": [format!("{CA}/authz")],
                                "finalize": format!("{CA}/finalize"),
                            });
                            (201, Some(format!("{CA}/order")), order)
                        }
                    }
                    _ => {
                        let problem = "urn:ietf:params:acme:error:serverInternal";
                        (500, None, serde_json::json!({ "type": problem }))
                    }
                };
                let mut response = axum::http::Response::builder()
                    .status(status)
                    .header("replay-nonce", "nonce");
                if let Some(location) = location {
                    response = response.header("location", location);
                }
                let response = response.body(Body::from(answer.to_string())).unwrap();
                Ok(BytesResponse::from(response))
            })
        }
    }

    /// A client of the stand-in `authority`, keeping its files in `dir`.
    fn client(dir: &Path, authority: &Arc<Mutex<Authority>>) -> (Client, Lines) {
        let authority = Arc::clone(authority);
        let (log, lines) = collecting_log();
        let client = Client {
            settings: AcmeSettings {
                email: None,
                directory: format!("{CA}/dir"),
            },
            host: "share.example.com".to_owned(),
            dir: dir.to_owned(),
            challenge: Resolver::new().challenge.clone(),
            connect: Arc::new(move || Ok(Box::new(StandIn(Arc::clone(&authority))))),
            account: None,
            unsaved: None,
            replaced_unproven: false,
            log,
        };
        (client, lines)
    }

    /// One attempt that must get as far as the order's authorization.
    async fn attempt_reaches_the_order(client: &mut Client) {
        let error = client.attempt().await.unwrap_err();
        assert!(
            error.starts_with("cannot read the authorization: "),
            "{error}"
        );
    }

    /// The account `dir/name` holds.
    fn account_id(dir: &Path, name: &str) -> String {
        let bytes = std::fs::read(dir.join(name)).unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        stored["credentials"]["id"].as_str().unwrap().to_owned()
    }

    const REFUSED: &str = "HTTPS: the Let's Encrypt account was refused; making a new one";

    // An account that was made but could not be saved is kept: the next attempt saves and uses
    // it, and makes no other. Nothing is ordered until it is saved.
    #[tokio::test]
    async fn unsaved_account_reused() {
        let data = tempfile::tempdir().unwrap();
        let dir = tls_dir(data.path());
        // A folder called cert.pem cannot be removed as a file, so the account is not saved.
        std::fs::create_dir_all(dir.join(CERT_FILE)).unwrap();
        let authority = Arc::new(Mutex::new(Authority::default()));
        let (mut client, _lines) = client(&dir, &authority);
        for _ in 0..2 {
            let error = client.attempt().await.unwrap_err();
            assert!(error.starts_with("cannot save the ACME account"), "{error}");
        }
        assert_eq!(authority.lock().unwrap().accounts_made, 1);
        assert!(authority.lock().unwrap().ordered_by.is_empty());

        std::fs::remove_dir(dir.join(CERT_FILE)).unwrap();
        attempt_reaches_the_order(&mut client).await;
        assert_eq!(authority.lock().unwrap().accounts_made, 1);
        assert_eq!(account_id(&dir, ACCOUNT_FILE), format!("{CA}/acct/1"));
    }

    #[test]
    fn account_gone_recognised() {
        let refused = |kind: &str| {
            let problem =
                serde_json::json!({ "type": format!("urn:ietf:params:acme:error:{kind}") });
            account_gone(&instant_acme::Error::Api(
                serde_json::from_value(problem).unwrap(),
            ))
        };
        assert!(refused("accountDoesNotExist"));
        assert!(refused("unauthorized"));
        assert!(!refused("rateLimited"));
        assert!(!account_gone(&instant_acme::Error::Str(
            "connection refused"
        )));
    }

    // A stored account the authority refuses as gone is moved to account.json.old and a new one
    // made, once, and the order goes on. The same authority's cached certificate stays. The
    // same holds for an account already in use.
    #[tokio::test]
    async fn gone_account_replaced() {
        let data = tempfile::tempdir().unwrap();
        let dir = tls_dir(data.path());
        let authority = Arc::new(Mutex::new(Authority::default()));
        let (mut first, _lines) = client(&dir, &authority);
        attempt_reaches_the_order(&mut first).await;
        write_private(&dir, CERT_FILE, b"cert").unwrap();
        write_private(&dir, KEY_FILE, b"key").unwrap();
        let account = |n: usize| format!("{CA}/acct/{n}");
        authority.lock().unwrap().gone.push(account(1));

        // As after a restart: the account is read from the file.
        let (mut client, lines) = client(&dir, &authority);
        attempt_reaches_the_order(&mut client).await;
        assert_eq!(authority.lock().unwrap().accounts_made, 2);
        assert_eq!(
            authority.lock().unwrap().ordered_by,
            [account(1), account(1), account(2)]
        );
        assert_eq!(account_id(&dir, ACCOUNT_FILE), account(2));
        assert_eq!(account_id(&dir, "account.json.old"), account(1));
        assert_eq!(std::fs::read(dir.join(CERT_FILE)).unwrap(), b"cert");
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), b"key");
        assert_eq!(
            *lines.lock().unwrap(),
            [(LogLevel::Problem, REFUSED.to_owned())]
        );

        // Refused while in use.
        authority.lock().unwrap().gone.push(account(2));
        attempt_reaches_the_order(&mut client).await;
        assert_eq!(authority.lock().unwrap().accounts_made, 3);
        assert_eq!(account_id(&dir, ACCOUNT_FILE), account(3));
        assert_eq!(account_id(&dir, "account.json.old"), account(2));
    }

    // An account made in this attempt is not replaced, and a replacement is not replaced again,
    // in this attempt or a later one, until an order on it has been accepted (final review,
    // Task 4 minor 1): an authority that refuses every order does not get an account an attempt.
    #[tokio::test]
    async fn an_account_is_replaced_at_most_once_until_an_order_is_accepted() {
        let data = tempfile::tempdir().unwrap();
        let dir = tls_dir(data.path());
        let authority = Arc::new(Mutex::new(Authority::default()));
        authority.lock().unwrap().refuses_all = true;
        let (mut client, _lines) = client(&dir, &authority);
        for made in [1, 2, 2, 2] {
            let error = client.attempt().await.unwrap_err();
            assert!(error.starts_with("cannot place the order: "), "{error}");
            assert_eq!(authority.lock().unwrap().accounts_made, made);
        }
        // One order in the first attempt, two (the account and its replacement) in the second,
        // one in each after.
        assert_eq!(authority.lock().unwrap().ordered_by.len(), 5);
        // Once an order on the replacement is accepted, it may be replaced again.
        authority.lock().unwrap().refuses_all = false;
        attempt_reaches_the_order(&mut client).await;
        authority.lock().unwrap().gone.push(format!("{CA}/acct/2"));
        attempt_reaches_the_order(&mut client).await;
        assert_eq!(authority.lock().unwrap().accounts_made, 3);
    }

    // A certificate that is already expired when it arrives is not ordered again and again:
    // at least five minutes pass between orders.
    #[tokio::test(start_paused = true)]
    async fn a_certificate_expired_on_arrival_does_not_loop() {
        let hour = 60 * MINUTE;
        let at = attempts_over(hour, move |now| valid(now - DAY, now - hour)).await;
        assert!(at.len() <= 13, "{} orders in an hour", at.len());
        for pair in at.windows(2) {
            assert!(pair[1] - pair[0] >= 5 * MINUTE, "{at:?}");
        }
    }

    // Moving to another authority (staging to production) drops the old authority's cached
    // certificate when the new account is saved, so a later start orders afresh even if the
    // first order with the new authority failed.
    #[test]
    fn a_new_account_drops_the_old_authoritys_certificate() {
        let data = tempfile::tempdir().unwrap();
        let dir = tls_dir(data.path());
        let staging = "https://acme-staging-v02.api.letsencrypt.org/directory";
        let production = crate::config::LETS_ENCRYPT_DIRECTORY;
        cache(&dir, "share.example.com", staging, 40 * DAY);
        let now = OffsetDateTime::now_utc();
        assert!(load_cached(&dir, "share.example.com", staging, now).is_some());
        let account = serde_json::json!({ "directory": production, "credentials": {} });
        save_new_account(&dir, account.to_string().as_bytes()).unwrap();
        assert!(!dir.join(CERT_FILE).exists());
        assert!(!dir.join(KEY_FILE).exists());
        assert!(load_cached(&dir, "share.example.com", production, now).is_none());
        assert!(load_cached(&dir, "share.example.com", staging, now).is_none());
    }

    #[test]
    fn start_warnings_for_another_port_and_an_ip_address() {
        let le = crate::config::LETS_ENCRYPT_DIRECTORY;
        assert!(start_warnings("share.example.com", le, 443).is_empty());
        assert!(start_warnings("share.example.com:443", le, 443).is_empty());
        assert_eq!(
            start_warnings("share.example.com:8443", le, 443),
            vec![
                "HTTPS: Let's Encrypt checks port 443; SHARECRAFT_PUBLIC_URL uses port 8443, so \
                 port 443 must also reach this server"
                    .to_owned()
            ]
        );
        let ip = start_warnings("192.0.2.1", le, 443);
        assert_eq!(ip.len(), 1);
        assert!(ip[0].contains("IP addresses only through its short-lived profile"));
        assert_eq!(start_warnings("[2001:db8::1]:8443", le, 443).len(), 2);
        // Another authority may issue for an IP address.
        assert!(start_warnings("192.0.2.1", "https://localhost:14000/dir", 443).is_empty());

        // Listening on another port than 443 is warned about as well.
        let listening = start_warnings("share.example.com", le, 8787);
        assert_eq!(listening.len(), 1);
        assert!(
            listening[0].contains("listens on port 8787"),
            "{listening:?}"
        );
    }

    #[test]
    fn the_certificate_host_has_no_port() {
        assert_eq!(certificate_host("share.example.com"), "share.example.com");
        assert_eq!(
            certificate_host("share.example.com:8443"),
            "share.example.com"
        );
        assert_eq!(certificate_host("[2001:db8::1]:8443"), "2001:db8::1");
        assert_eq!(certificate_host("[2001:db8::1]"), "2001:db8::1");
        assert_eq!(certificate_host("192.0.2.1:8443"), "192.0.2.1");
    }

    // A temporary file left by a crash is replaced, not reused with its old permissions.
    #[test]
    fn a_stale_temporary_file_is_replaced() {
        let data = tempfile::tempdir().unwrap();
        let dir = tls_dir(data.path());
        private_dir(&dir).unwrap();
        let stale = dir.join(format!("{KEY_FILE}.tmp"));
        std::fs::write(&stale, b"old and longer").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_private(&dir, KEY_FILE, b"new").unwrap();
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), b"new");
        assert!(!stale.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.join(KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    // Saved files replace the old ones whole and leave no temporary file behind.
    #[test]
    fn files_are_written_whole() {
        let data = tempfile::tempdir().unwrap();
        let dir = tls_dir(data.path());
        write_private(&dir, KEY_FILE, b"one").unwrap();
        write_private(&dir, KEY_FILE, b"two").unwrap();
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), b"two");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(KEY_FILE)]);
    }

    #[cfg(unix)]
    #[test]
    fn tls_dir_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let data = tempfile::tempdir().unwrap();
        let dir = tls_dir(data.path());
        write_private(&dir, KEY_FILE, b"key").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(KEY_FILE)), 0o600);
    }
}
