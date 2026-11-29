// Ported from DriveCraft src/auth.rs at 60d012d (MIT, ThineCraft)
//! The administrator's sign-in to Microsoft 365, by device code.
//!
//! An administrator opens a Microsoft page, types a short code and signs in. ShareCraft polls
//! the token endpoint until Microsoft says yes, no or "not yet". What comes back is an
//! [`AdminTokens`] value held in memory by the run that asked for it and dropped when the run
//! ends. There is no refresh token, no `offline_access`, no token file and no row: if an answer
//! carries a refresh token anyway, it is never read.
//!
//! What never leaves this module: a token, a device code, a user code (except through
//! [`DeviceCode::user_code`], once, in the start answer), or a word of an answer's text. Only
//! the `error` word and the numeric `error_codes` of a failed answer are read; the
//! `error_description` never is. Nothing here logs.
//!
//! Secret strings (the access token, the ID token, the device code, the user code) are moved
//! out of the parsed answer rather than cloned, and every copy this module owns is wiped when
//! it is finished with: the answer's body, the parsed JSON, the request form and the moved
//! strings. Wiping is best effort.
//!
//! What is not wiped: the copies inside reqwest, hyper and the TLS library (the request body
//! handed to reqwest, each response chunk and the TLS records), serde_json's parsing scratch,
//! the growth copies of the form string built by `graph_auth::form`, memory the allocator has
//! already freed, registers and stack slots, and anything the operating system swaps out or
//! writes to a crash dump. The bearer token lent out by [`AdminTokens::bearer`] is copied into
//! request headers by whoever uses it, and those copies are theirs.

use std::fmt;
use std::time::{Duration, Instant};

use base64::Engine as _;
use reqwest::Url;
use reqwest::header::CONTENT_TYPE;
use serde_json::Value;

use crate::graph::{GraphBases, join};
use crate::graph_auth::form;

/// Work and school accounts only; the sign-in authority is `{login}/organizations/oauth2/v2.0/`.
pub const DEFAULT_TENANT: &str = "organizations";

const GRAPH: &str = "https://graph.microsoft.com/";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// How long one request to the sign-in service may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// What `slow_down` adds to the wait between polls.
const SLOW_DOWN: Duration = Duration::from_secs(5);
/// Used when the service does not say how long a token lasts.
const DEFAULT_LIFETIME: Duration = Duration::from_secs(3600);
/// The wait between polls never grows past this because of `slow_down` or a service hiccup.
const LONGEST_INTERVAL: Duration = Duration::from_secs(60);
/// The most body a token or device-code answer may have; it is read into one buffer of this size
/// so no growth copy is left behind.
const MAX_BODY: usize = 64 * 1024;
/// Network errors in a row a poll rides out before the run ends as `Offline`.
const NETWORK_RETRIES: u8 = 2;

/// What a sign-in is asking permission for. Each asks only for what its job needs, in full
/// names, and never `offline_access`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigninScopes {
    /// Set up: the app and its permission.
    Setup,
    /// Set up with a first library: also grants a site.
    SetupWithLibrary,
    /// Grant access to a site.
    Grant,
    /// Renew the client secret.
    Renew,
}

impl SigninScopes {
    /// The `scope` form value: `openid` and the Graph permissions this job needs.
    #[must_use]
    pub fn scope(self) -> String {
        let names: &[&str] = match self {
            SigninScopes::Setup => &[
                "Application.ReadWrite.All",
                "AppRoleAssignment.ReadWrite.All",
            ],
            SigninScopes::SetupWithLibrary => &[
                "Application.ReadWrite.All",
                "AppRoleAssignment.ReadWrite.All",
                "Sites.FullControl.All",
            ],
            SigninScopes::Grant => &["Sites.FullControl.All"],
            SigninScopes::Renew => &["Application.ReadWrite.All"],
        };
        let mut scope = "openid".to_owned();
        for name in names {
            scope.push(' ');
            scope.push_str(GRAPH);
            scope.push_str(name);
        }
        scope
    }
}

/// Waits and bounds of the sign-in and of the steps after it. A test lowers them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigninTiming {
    /// The least time between polls, whatever the service asks for.
    pub poll_floor: Duration,
    /// The longest a device code is waited for, whatever the service says.
    pub code_cap: Duration,
    /// Waits between tries while a new app or service principal is not yet known everywhere.
    pub object_waits: Vec<Duration>,
    /// The most that wait may take in all.
    pub object_bound: Duration,
    /// Waits between tries while a new secret is not yet accepted.
    pub secret_waits: Vec<Duration>,
    /// The most that wait may take in all.
    pub secret_bound: Duration,
    /// Waits between tries while a new site grant is not yet in force.
    pub grant_waits: Vec<Duration>,
    /// The most that wait may take in all.
    pub grant_bound: Duration,
    /// A run that is this old and still active is treated as failed.
    pub stale_after: Duration,
    /// A saved setup client younger than this may not be usable yet (D112).
    pub new_client_age: Duration,
    /// The wait between device-code tries while a new setup client is not known yet.
    pub new_client_retry_every: Duration,
    /// The most those tries may take in all.
    pub new_client_retry_for: Duration,
}

impl Default for SigninTiming {
    fn default() -> Self {
        let seconds = |list: &[u64]| list.iter().map(|s| Duration::from_secs(*s)).collect();
        SigninTiming {
            poll_floor: Duration::from_secs(5),
            code_cap: Duration::from_secs(900),
            object_waits: seconds(&[2, 4, 8, 15, 15, 15]),
            object_bound: Duration::from_secs(60),
            secret_waits: seconds(&[5, 10, 20, 30]),
            secret_bound: Duration::from_secs(300),
            grant_waits: seconds(&[5, 10, 20, 30]),
            grant_bound: Duration::from_secs(300),
            stale_after: Duration::from_secs(30 * 60),
            new_client_age: Duration::from_secs(30 * 60),
            new_client_retry_every: Duration::from_secs(10),
            new_client_retry_for: Duration::from_secs(120),
        }
    }
}

// ---- failures ----------------------------------------------------------------------------------

/// Why a sign-in did not give tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigninFailure {
    Declined,
    Expired,
    ConditionalAccess,
    NeedsConsent,
    UnverifiedBlocked,
    AppMissing,
    PersonalAccount,
    WrongOrganisation,
    Cancelled,
    Offline,
    Other,
}

impl SigninFailure {
    /// What the administrator is told, in plain words. `organisation` is the name in the
    /// SharePoint address (`contoso`) and `host` the address (`contoso.sharepoint.com`).
    #[must_use]
    pub fn sentence(self, organisation: &str, host: &str) -> String {
        match self {
            SigninFailure::Declined => {
                "The sign-in was declined. Nothing was changed in Microsoft 365.".to_owned()
            }
            SigninFailure::Expired => "The code ran out before the sign-in finished. Nothing was \
                changed. Choose Set up with Microsoft to get a new code."
                .to_owned(),
            SigninFailure::ConditionalAccess => "Your organisation's Conditional Access rules do \
                not allow this kind of sign-in. Set ShareCraft up by hand instead, with the steps \
                below."
                .to_owned(),
            SigninFailure::NeedsConsent => "An administrator has to agree to ShareCraft Setup for \
                your organisation first. Sign in with a Global Administrator, a Privileged Role \
                Administrator or a Cloud Application Administrator."
                .to_owned(),
            SigninFailure::UnverifiedBlocked => "Your organisation does not allow consent to \
                ShareCraft Setup, because its publisher is not verified yet. Ask a Global \
                Administrator to allow it, or set ShareCraft up by hand."
                .to_owned(),
            SigninFailure::AppMissing => "Microsoft could not find the ShareCraft Setup app. Set \
                ShareCraft up by hand, and tell whoever runs this ShareCraft."
                .to_owned(),
            SigninFailure::PersonalAccount => format!(
                "That is a personal Microsoft account. Sign in with a work or school account of \
                 {organisation}."
            ),
            SigninFailure::WrongOrganisation => format!(
                "You signed in to a different organisation from {host}. Sign in with an account \
                 of that organisation. Nothing was changed."
            ),
            SigninFailure::Cancelled => "Cancelled. Nothing more was changed.".to_owned(),
            SigninFailure::Offline => "Microsoft's sign-in service could not be reached. Nothing \
                was changed. Try again, or set ShareCraft up by hand."
                .to_owned(),
            SigninFailure::Other => "Microsoft's sign-in service did not complete the sign-in. \
                Nothing was changed. Try again, or set ShareCraft up by hand."
                .to_owned(),
        }
    }

    /// The word kept in the run row and the `graph_signin.failed` event.
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            SigninFailure::Declined => "declined",
            SigninFailure::Expired => "expired",
            SigninFailure::ConditionalAccess => "conditional_access",
            SigninFailure::NeedsConsent => "consent",
            SigninFailure::UnverifiedBlocked => "unverified",
            SigninFailure::AppMissing => "app_missing",
            SigninFailure::PersonalAccount => "personal_account",
            SigninFailure::WrongOrganisation => "wrong_organisation",
            SigninFailure::Cancelled => "cancelled",
            SigninFailure::Offline => "offline",
            SigninFailure::Other => "other",
        }
    }

    /// Whether the page opens "Set it up by hand" for this failure.
    #[must_use]
    pub fn opens_manual(self) -> bool {
        matches!(
            self,
            SigninFailure::ConditionalAccess | SigninFailure::UnverifiedBlocked
        )
    }
}

/// The failure for a refused sign-in answer: the AADSTS numbers in `codes` decide first (the
/// first one that is known), and the `error` word only when none is.
#[must_use]
pub fn failure_for(error: &str, codes: &[u64]) -> SigninFailure {
    for code in codes {
        match code {
            53000..=53004 => return SigninFailure::ConditionalAccess,
            65001 | 90094 => return SigninFailure::NeedsConsent,
            90095 => return SigninFailure::UnverifiedBlocked,
            700_016 => return SigninFailure::AppMissing,
            500_200 | 50_020 => return SigninFailure::PersonalAccount,
            _ => {}
        }
    }
    match error {
        "authorization_declined" => SigninFailure::Declined,
        "expired_token" | "bad_verification_code" => SigninFailure::Expired,
        _ => SigninFailure::Other,
    }
}

// ---- secrets in memory ---------------------------------------------------------------------------

/// Overwrites `bytes` with zeros.
pub(crate) fn wipe_bytes(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(&*bytes);
}

/// Overwrites a string's bytes with zeros and empties it. Best effort, not a guarantee: the
/// compiler is told not to drop the writes, but copies made elsewhere (see the module notes)
/// and memory already freed are out of its reach.
pub(crate) fn wipe(text: &mut String) {
    let mut bytes = std::mem::take(text).into_bytes();
    wipe_bytes(&mut bytes);
}

/// Wipes every string in a parsed answer (object keys are names, not secrets).
pub(crate) fn wipe_value(value: &mut Value) {
    match value {
        Value::String(text) => wipe(text),
        Value::Array(items) => items.iter_mut().for_each(wipe_value),
        Value::Object(map) => map.iter_mut().for_each(|(_, item)| wipe_value(item)),
        _ => {}
    }
}

/// A secret string that wipes itself when dropped.
pub(crate) struct Wiped(String);

impl Wiped {
    /// The string, moved out; this value is left empty.
    pub(crate) fn into_inner(mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

impl Drop for Wiped {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Moves the non-empty string `name` out of an object, leaving nothing behind to clone.
pub(crate) fn take_string(value: &mut Value, name: &str) -> Option<Wiped> {
    match value.get_mut(name)? {
        Value::String(text) if !text.is_empty() => Some(Wiped(std::mem::take(text))),
        _ => None,
    }
}

/// The administrator's tokens: held by one run, in memory only, wiped when dropped. Its `Debug`
/// shows nothing of them; it has no `Display`, `Clone` or `Serialize`.
pub struct AdminTokens {
    access: String,
    tenant_id: String,
    account: String,
    expires: Instant,
}

impl AdminTokens {
    pub(crate) fn new(
        access: String,
        tenant_id: String,
        account: String,
        lifetime: Duration,
    ) -> Self {
        let now = Instant::now();
        AdminTokens {
            access,
            tenant_id,
            account,
            expires: now.checked_add(lifetime).unwrap_or(now),
        }
    }

    /// The access token, for the `Authorization: Bearer` header only.
    #[must_use]
    pub fn bearer(&self) -> &str {
        &self.access
    }

    /// The directory (tenant) id the administrator signed in to, in lower case.
    #[must_use]
    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    /// The account that signed in (`preferred_username`).
    #[must_use]
    pub fn account(&self) -> &str {
        &self.account
    }

    /// When the access token runs out.
    #[must_use]
    pub fn expires(&self) -> Instant {
        self.expires
    }

    /// Checks the sign-in is to the organisation the address belongs to.
    ///
    /// # Errors
    /// `WrongOrganisation` when the tenant differs from `expected`.
    pub fn check_tenant(&self, expected: &str) -> Result<(), SigninFailure> {
        if self.tenant_id.eq_ignore_ascii_case(expected.trim()) {
            Ok(())
        } else {
            Err(SigninFailure::WrongOrganisation)
        }
    }
}

impl fmt::Debug for AdminTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminTokens")
            .field("access", &"[hidden]")
            .field("tenant_id", &"[hidden]")
            .field("account", &"[hidden]")
            .finish_non_exhaustive()
    }
}

impl Drop for AdminTokens {
    fn drop(&mut self) {
        wipe(&mut self.access);
        wipe(&mut self.tenant_id);
        wipe(&mut self.account);
    }
}

// ---- the device code -------------------------------------------------------------------------------

/// A device code that is waiting for the administrator.
pub struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: Url,
    expires_at: Instant,
    interval: Duration,
    /// Network errors in a row so far.
    failures: u8,
}

impl DeviceCode {
    /// Makes the wait five seconds longer, up to [`LONGEST_INTERVAL`] (a wait already longer
    /// than that is left as it is).
    fn lengthen(&mut self) {
        let longer = self.interval + SLOW_DOWN;
        self.interval = if longer > LONGEST_INTERVAL {
            LONGEST_INTERVAL.max(self.interval)
        } else {
            longer
        };
    }

    /// The short code the administrator types. Shown once, in the start answer.
    #[must_use]
    pub fn user_code(&self) -> &str {
        &self.user_code
    }

    /// The Microsoft page the administrator opens.
    #[must_use]
    pub fn verification_uri(&self) -> &Url {
        &self.verification_uri
    }

    /// When the code stops working.
    #[must_use]
    pub fn expires_at(&self) -> Instant {
        self.expires_at
    }

    /// How long to wait before the next poll.
    #[must_use]
    pub fn wait(&self) -> Duration {
        self.interval
    }

    /// Whether the code has run out.
    #[must_use]
    pub fn expired(&self) -> bool {
        Instant::now() >= self.expires_at
    }

    /// One poll of the token endpoint. Past the code's end this answers `Expired` without
    /// asking. `slow_down`, a 429 and a 5xx make the wait five seconds longer (never past a
    /// minute). A network error is answered `Pending` twice in a row, with the usual wait, and
    /// ends the run as `Offline` the third time. A refresh token in the answer is never read.
    pub async fn poll(
        &mut self,
        client: &reqwest::Client,
        bases: &GraphBases,
        client_id: &str,
    ) -> Poll {
        if self.expired() {
            return Poll::Failed(SigninFailure::Expired);
        }
        let body = form(&[
            ("grant_type", DEVICE_GRANT),
            ("client_id", client_id),
            ("device_code", &self.device_code),
        ]);
        let answer = match token_request(client, bases, body).await {
            Ok(answer) => answer,
            Err(SigninFailure::Offline) => {
                self.failures += 1;
                return if self.failures > NETWORK_RETRIES {
                    Poll::Failed(SigninFailure::Offline)
                } else {
                    Poll::Pending
                };
            }
            Err(failure) => return Poll::Failed(failure),
        };
        self.failures = 0;
        if answer.transient {
            // A hiccup at the service: ask again after a longer wait. The code's own end
            // still stops the run.
            self.lengthen();
            return Poll::Pending;
        }
        let Some(mut value) = answer.value else {
            return Poll::Failed(SigninFailure::Other);
        };
        let outcome = if answer.success {
            match read_tokens(&mut value) {
                Ok(tokens) => Poll::Done(tokens),
                Err(failure) => Poll::Failed(failure),
            }
        } else {
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match error {
                "authorization_pending" => Poll::Pending,
                "slow_down" => {
                    self.lengthen();
                    Poll::Pending
                }
                _ => Poll::Failed(failure_for(error, &error_codes(&value))),
            }
        };
        wipe_value(&mut value);
        outcome
    }
}

impl fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCode")
            .field("device_code", &"[hidden]")
            .field("user_code", &"[hidden]")
            .finish_non_exhaustive()
    }
}

impl Drop for DeviceCode {
    fn drop(&mut self) {
        wipe(&mut self.device_code);
        wipe(&mut self.user_code);
    }
}

/// What one poll found.
#[derive(Debug)]
pub enum Poll {
    /// Not yet: wait [`DeviceCode::wait`] and ask again.
    Pending,
    /// The administrator signed in.
    Done(AdminTokens),
    /// The sign-in ended without tokens.
    Failed(SigninFailure),
}

/// Asks for a device code.
///
/// # Errors
/// `Offline` when the sign-in service cannot be reached; `Other` for an answer that cannot be
/// read or whose verification address is not Microsoft's; otherwise what [`failure_for`] makes
/// of a refusal.
pub async fn start_device_code(
    client: &reqwest::Client,
    bases: &GraphBases,
    client_id: &str,
    scopes: SigninScopes,
    timing: &SigninTiming,
) -> Result<DeviceCode, SigninFailure> {
    let url = join(
        &bases.login,
        &[DEFAULT_TENANT, "oauth2", "v2.0", "devicecode"],
    )
    .map_err(|_| SigninFailure::Other)?;
    let body = form(&[("client_id", client_id), ("scope", &scopes.scope())]);
    // The error is dropped: its text can name the address.
    let response = client
        .post(url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .timeout(REQUEST_TIMEOUT)
        .body(body)
        .send()
        .await
        .map_err(|_| SigninFailure::Offline)?;
    let success = response.status().is_success();
    let body = read_body(response).await?;
    let mut value = parse_body(body).ok_or(SigninFailure::Other)?;
    let outcome = if success {
        read_device_code(&mut value, bases, timing)
    } else {
        let error = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Err(match failure_for(error, &error_codes(&value)) {
            // Declined and expired mean nothing before a code exists.
            SigninFailure::Declined | SigninFailure::Expired => SigninFailure::Other,
            other => other,
        })
    };
    wipe_value(&mut value);
    outcome
}

/// The device code in a successful answer; its secret strings are moved out of `value`.
fn read_device_code(
    value: &mut Value,
    bases: &GraphBases,
    timing: &SigninTiming,
) -> Result<DeviceCode, SigninFailure> {
    let device_code = take_string(value, "device_code");
    let user_code = take_string(value, "user_code");
    let (Some(device_code), Some(user_code)) = (device_code, user_code) else {
        return Err(SigninFailure::Other);
    };
    let verification_uri = value
        .get("verification_uri")
        .and_then(Value::as_str)
        .and_then(|address| Url::parse(address).ok())
        .ok_or(SigninFailure::Other)?;
    if !verification_uri_allowed(&verification_uri, bases.is_loopback()) {
        return Err(SigninFailure::Other);
    }
    let expires_in = seconds(value.get("expires_in")).ok_or(SigninFailure::Other)?;
    let interval = seconds(value.get("interval")).unwrap_or(5);
    let lasts = Duration::from_secs(expires_in).min(timing.code_cap);
    let now = Instant::now();
    Ok(DeviceCode {
        device_code: device_code.into_inner(),
        user_code: user_code.into_inner(),
        verification_uri,
        expires_at: now.checked_add(lasts).unwrap_or(now),
        interval: Duration::from_secs(interval).max(timing.poll_floor),
        failures: 0,
    })
}

/// Whether the address the administrator is sent to is one ShareCraft may show: with loopback
/// (test) bases, `http://127.0.0.1:<port>/…`; otherwise `https` on `microsoft.com`, a
/// subdomain of it, or `login.microsoft.com`, with no user name and no port.
#[must_use]
pub fn verification_uri_allowed(uri: &Url, loopback: bool) -> bool {
    if !uri.username().is_empty() || uri.password().is_some() {
        return false;
    }
    if loopback {
        return uri.scheme() == "http"
            && uri.host_str() == Some("127.0.0.1")
            && uri.port().is_some();
    }
    let Some(host) = uri.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    uri.scheme() == "https"
        && uri.port().is_none()
        && (host == "microsoft.com"
            || host == "login.microsoft.com"
            || host.ends_with(".microsoft.com"))
}

// ---- reading answers ---------------------------------------------------------------------------------

/// One answer of the token endpoint, before it is understood.
struct TokenAnswer {
    success: bool,
    /// A status that means "try again later" (429 or 5xx).
    transient: bool,
    value: Option<Value>,
}

/// Sends a token request and wipes `body` (it holds the device code) once it is sent. Network
/// errors become `Offline`; their text is dropped.
async fn token_request(
    client: &reqwest::Client,
    bases: &GraphBases,
    mut body: String,
) -> Result<TokenAnswer, SigninFailure> {
    let outcome = exchange(client, bases, &body).await;
    wipe(&mut body);
    outcome
}

async fn exchange(
    client: &reqwest::Client,
    bases: &GraphBases,
    body: &str,
) -> Result<TokenAnswer, SigninFailure> {
    let url = join(&bases.login, &[DEFAULT_TENANT, "oauth2", "v2.0", "token"])
        .map_err(|_| SigninFailure::Other)?;
    let response = client
        .post(url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .timeout(REQUEST_TIMEOUT)
        .body(body.as_bytes().to_vec())
        .send()
        .await
        .map_err(|_| SigninFailure::Offline)?;
    let status = response.status();
    let transient = status.as_u16() == 429 || status.is_server_error();
    let body = read_body(response).await?;
    Ok(TokenAnswer {
        success: status.is_success(),
        transient,
        value: parse_body(body),
    })
}

/// The body of an answer in one buffer this module owns, at most [`MAX_BODY`] bytes. The
/// buffer is made at full size first, so growing it leaves no unwiped copy behind.
async fn read_body(mut response: reqwest::Response) -> Result<Vec<u8>, SigninFailure> {
    let mut body = Vec::with_capacity(MAX_BODY);
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > MAX_BODY {
                    wipe_bytes(&mut body);
                    return Err(SigninFailure::Other);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(_) => {
                wipe_bytes(&mut body);
                return Err(SigninFailure::Offline);
            }
        }
    }
}

/// `body` as JSON, wiped once it is parsed.
fn parse_body(mut body: Vec<u8>) -> Option<Value> {
    let value = serde_json::from_slice(&body).ok();
    wipe_bytes(&mut body);
    value
}

/// The numeric `error_codes` of a refusal.
fn error_codes(value: &Value) -> Vec<u64> {
    value
        .get("error_codes")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

/// A whole number of seconds given as a number or a string.
fn seconds(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

/// The tokens in a successful answer. Only `access_token`, `expires_in` and the ID token's
/// `tid` and `preferred_username` are read; a `refresh_token` never is.
fn read_tokens(value: &mut Value) -> Result<AdminTokens, SigninFailure> {
    let access = take_string(value, "access_token").ok_or(SigninFailure::Other)?;
    let id_token = take_string(value, "id_token").ok_or(SigninFailure::Other)?;
    let mut claims = id_claims(&id_token.0).ok_or(SigninFailure::Other)?;
    drop(id_token);
    let tenant_id = take_string(&mut claims, "tid");
    let account = take_string(&mut claims, "preferred_username");
    wipe_value(&mut claims);
    let mut tenant_id = tenant_id.ok_or(SigninFailure::Other)?.into_inner();
    tenant_id.make_ascii_lowercase();
    let account = account.map(Wiped::into_inner).unwrap_or_default();
    let lifetime = seconds(value.get("expires_in")).map_or(DEFAULT_LIFETIME, Duration::from_secs);
    Ok(AdminTokens::new(
        access.into_inner(),
        tenant_id,
        account,
        lifetime,
    ))
}

/// The claims in the middle part of an ID token. The signature is not checked: the token came
/// straight from the token endpoint over TLS. The decoded bytes are wiped.
fn id_claims(id_token: &str) -> Option<Value> {
    let middle = id_token.split('.').nth(1)?.trim_end_matches('=');
    let mut bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(middle)
        .ok()?;
    let claims = serde_json::from_slice(&bytes).ok();
    wipe_bytes(&mut bytes);
    claims
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn scopes_per_purpose_never_offline_access() {
        let app = "https://graph.microsoft.com/Application.ReadWrite.All";
        let assign = "https://graph.microsoft.com/AppRoleAssignment.ReadWrite.All";
        let sites = "https://graph.microsoft.com/Sites.FullControl.All";
        for (purpose, wanted, unwanted) in [
            (SigninScopes::Setup, vec![app, assign], vec![sites]),
            (
                SigninScopes::SetupWithLibrary,
                vec![app, assign, sites],
                vec![],
            ),
            (SigninScopes::Grant, vec![sites], vec![app, assign]),
            (SigninScopes::Renew, vec![app], vec![assign, sites]),
        ] {
            let scope = purpose.scope();
            assert!(scope.starts_with("openid"), "{scope}");
            assert!(!scope.contains("offline_access"), "{scope}");
            let parts: Vec<&str> = scope.split(' ').collect();
            assert_eq!(parts.len(), wanted.len() + 1, "{scope}");
            for name in wanted {
                assert!(parts.contains(&name), "{scope}");
            }
            for name in unwanted {
                assert!(!parts.contains(&name), "{scope}");
            }
        }
    }

    #[test]
    fn failure_codes_map_to_sentences() {
        assert_eq!(
            failure_for("invalid_grant", &[53003]),
            SigninFailure::ConditionalAccess
        );
        assert!(SigninFailure::ConditionalAccess.opens_manual());
        assert!(SigninFailure::UnverifiedBlocked.opens_manual());
        assert!(!SigninFailure::NeedsConsent.opens_manual());
        for code in 53000..=53004 {
            assert_eq!(
                failure_for("invalid_grant", &[code]),
                SigninFailure::ConditionalAccess
            );
        }
        assert_eq!(failure_for("x", &[65001]), SigninFailure::NeedsConsent);
        assert_eq!(failure_for("x", &[90094]), SigninFailure::NeedsConsent);
        assert_eq!(failure_for("x", &[90095]), SigninFailure::UnverifiedBlocked);
        assert_eq!(failure_for("x", &[700_016]), SigninFailure::AppMissing);
        assert_eq!(failure_for("x", &[500_200]), SigninFailure::PersonalAccount);
        assert_eq!(failure_for("x", &[50_020]), SigninFailure::PersonalAccount);
        assert_eq!(failure_for("invalid_grant", &[12345]), SigninFailure::Other);
        // The error word decides only when no code matches.
        assert_eq!(
            failure_for("authorization_declined", &[]),
            SigninFailure::Declined
        );
        assert_eq!(failure_for("expired_token", &[]), SigninFailure::Expired);
        assert_eq!(
            failure_for("bad_verification_code", &[]),
            SigninFailure::Expired
        );
        assert_eq!(
            failure_for("authorization_declined", &[53003]),
            SigninFailure::ConditionalAccess
        );
        // Every failure has a sentence and a reason word.
        for failure in [
            SigninFailure::Declined,
            SigninFailure::Expired,
            SigninFailure::ConditionalAccess,
            SigninFailure::NeedsConsent,
            SigninFailure::UnverifiedBlocked,
            SigninFailure::AppMissing,
            SigninFailure::PersonalAccount,
            SigninFailure::WrongOrganisation,
            SigninFailure::Cancelled,
            SigninFailure::Offline,
            SigninFailure::Other,
        ] {
            assert!(
                !failure
                    .sentence("contoso", "contoso.sharepoint.com")
                    .is_empty()
            );
            assert!(!failure.reason().is_empty());
        }
        assert!(
            SigninFailure::WrongOrganisation
                .sentence("contoso", "contoso.sharepoint.com")
                .contains("different organisation from contoso.sharepoint.com")
        );
        assert!(
            SigninFailure::PersonalAccount
                .sentence("contoso", "contoso.sharepoint.com")
                .ends_with("work or school account of contoso.")
        );
    }

    #[test]
    fn verification_uri_rules() {
        let ok = |text: &str, loopback: bool| {
            verification_uri_allowed(&Url::parse(text).unwrap(), loopback)
        };
        assert!(ok("https://microsoft.com/devicelogin", false));
        assert!(ok("https://www.microsoft.com/link", false));
        assert!(ok("https://login.microsoft.com/device", false));
        assert!(!ok("http://microsoft.com/devicelogin", false));
        assert!(!ok("https://microsoft.com.evil.example/devicelogin", false));
        assert!(!ok("https://evilmicrosoft.com/devicelogin", false));
        assert!(!ok("https://user@microsoft.com/devicelogin", false));
        assert!(!ok("https://microsoft.com:8443/devicelogin", false));
        assert!(!ok("http://127.0.0.1:8210/device", false));
        assert!(ok("http://127.0.0.1:8210/device", true));
        assert!(!ok("http://localhost:8210/device", true));
        assert!(!ok("https://127.0.0.1:8210/device", true));
        assert!(!ok("https://microsoft.com/devicelogin", true));
    }

    #[test]
    fn debug_hides_everything() {
        let tokens = AdminTokens::new(
            "access-secret-value".to_owned(),
            "3a5b1c2d-0000-4000-8000-1234567890ab".to_owned(),
            "admin@contoso.onmicrosoft.com".to_owned(),
            Duration::from_secs(60),
        );
        let shown = format!("{tokens:?}");
        for secret in ["access-secret-value", "3a5b1c2d", "admin@contoso"] {
            assert!(!shown.contains(secret), "{shown}");
        }
        assert!(shown.contains("[hidden]"));
        let code = DeviceCode {
            device_code: "device-secret-value".to_owned(),
            user_code: "ABCD-EFGH".to_owned(),
            verification_uri: Url::parse("https://microsoft.com/devicelogin").unwrap(),
            expires_at: Instant::now(),
            interval: Duration::from_secs(5),
            failures: 0,
        };
        let shown = format!("{code:?}");
        assert!(!shown.contains("device-secret-value"), "{shown}");
        assert!(!shown.contains("ABCD-EFGH"), "{shown}");
        assert!(shown.contains("[hidden]"));
    }

    #[test]
    fn id_token_claims_accept_padding() {
        let claims = br#"{"tid":"abc","preferred_username":"a@b"}"#;
        let padded = base64::engine::general_purpose::URL_SAFE.encode(claims);
        let bare = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        for middle in [padded, bare] {
            let token = format!("e30.{middle}.");
            let value = id_claims(&token).unwrap();
            assert_eq!(value.get("tid").and_then(Value::as_str), Some("abc"));
        }
        assert!(id_claims("nodots").is_none());
        assert!(id_claims("a.!!!.c").is_none());
    }

    fn code_with(interval: Duration) -> DeviceCode {
        DeviceCode {
            device_code: "d".to_owned(),
            user_code: "u".to_owned(),
            verification_uri: Url::parse("https://microsoft.com/devicelogin").unwrap(),
            expires_at: Instant::now(),
            interval,
            failures: 0,
        }
    }

    #[test]
    fn interval_grows_by_five_seconds_up_to_a_minute() {
        let mut code = code_with(Duration::from_secs(5));
        code.lengthen();
        assert_eq!(code.wait(), Duration::from_secs(10));
        let mut code = code_with(Duration::from_secs(58));
        code.lengthen();
        assert_eq!(code.wait(), Duration::from_secs(60));
        code.lengthen();
        assert_eq!(code.wait(), Duration::from_secs(60));
        // A wait the service asked for that is already longer is not cut.
        let mut code = code_with(Duration::from_secs(90));
        code.lengthen();
        assert_eq!(code.wait(), Duration::from_secs(90));
    }

    #[test]
    fn secrets_are_moved_out_and_wiped() {
        let mut value: Value =
            serde_json::from_str(r#"{"access_token":"abc","n":{"x":["def"]},"e":""}"#).unwrap();
        let taken = take_string(&mut value, "access_token").unwrap();
        assert_eq!(taken.0, "abc");
        assert_eq!(value.get("access_token").and_then(Value::as_str), Some(""));
        assert!(take_string(&mut value, "e").is_none());
        assert!(take_string(&mut value, "missing").is_none());
        wipe_value(&mut value);
        assert_eq!(value.pointer("/n/x/0").and_then(Value::as_str), Some(""));
        let mut bytes = *b"secret";
        wipe_bytes(&mut bytes);
        assert_eq!(bytes, [0u8; 6]);
    }

    #[test]
    fn wipe_empties_the_string() {
        let mut text = "secret".to_owned();
        wipe(&mut text);
        assert!(text.is_empty());
    }
}
