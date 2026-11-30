// Ported from DriveCraft src/auth.rs at 60d012d (MIT, ThineCraft)
//! The administrator's sign-in to Microsoft 365, in the browser: the authorization code flow with
//! PKCE (D114 to D124).
//!
//! The page opens Microsoft's sign-in page at [`authorize_url`] in a new tab; Microsoft sends the
//! browser back to ShareCraft's callback with a code and the state, and the run that asked
//! redeems the code with [`redeem_code`] and its PKCE verifier, with no client secret. What comes
//! back is an [`AdminTokens`] value held in memory by that run and dropped when it ends. There is
//! no refresh token, no `offline_access`, no token file and no row: if an answer carries a refresh
//! token anyway, it is never read.
//!
//! The verifier, the state and the nonce ([`Pkce`]) live only in memory, in [`PendingSignins`],
//! keyed by the SHA-256 of the state (D118). They are never written to the database or logged.
//!
//! What never leaves this module: a token, a code, a verifier, or a word of an answer's text. Only
//! the `error` word and the numeric `error_codes` of a failed answer are read; the
//! `error_description` never is. Nothing here logs.
//!
//! Secret strings (the access token, the ID token, the code, the verifier, the state and the
//! nonce) are moved rather than cloned where this module can, and every copy it owns is wiped
//! when it is finished with: the answer's body, the parsed JSON, the request form and the moved
//! strings. Wiping is best effort.
//!
//! What is not wiped: the copies inside reqwest, hyper and the TLS library (the request body
//! handed to reqwest, each response chunk and the TLS records), serde_json's parsing scratch,
//! the growth copies of the form string built by `graph_auth::form`, the authorize address
//! handed to the page, memory the allocator has already freed, registers and stack slots, and
//! anything the operating system swaps out or writes to a crash dump. The bearer token lent out
//! by [`AdminTokens::bearer`] is copied into request headers by whoever uses it, and those copies
//! are theirs.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use collab_core::ids::UserId;
use reqwest::Url;
use reqwest::header::CONTENT_TYPE;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::graph::{GraphBases, join};
use crate::graph_auth::form;

/// Work and school accounts only; the sign-in authority is `{login}/organizations/oauth2/v2.0/`.
pub const DEFAULT_TENANT: &str = "organizations";

const GRAPH: &str = "https://graph.microsoft.com/";
/// How long one request to the sign-in service may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Used when the service does not say how long a token lasts.
const DEFAULT_LIFETIME: Duration = Duration::from_secs(3600);
/// The most body a token answer may have; it is read into one buffer of this size so no growth
/// copy is left behind.
const MAX_BODY: usize = 64 * 1024;
/// The bytes of randomness in a verifier, a state and a nonce (D118).
const RANDOM_BYTES: usize = 32;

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
    /// How long a run waits for Microsoft to send the browser back, and how long the state
    /// works (D118, D120).
    pub signin_wait: Duration,
    /// How often a run that waits for the browser records that it waits, and so finds out it
    /// was cancelled (D120).
    pub wait_check: Duration,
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
}

impl Default for SigninTiming {
    fn default() -> Self {
        let seconds = |list: &[u64]| list.iter().map(|s| Duration::from_secs(*s)).collect();
        SigninTiming {
            signin_wait: Duration::from_secs(10 * 60),
            wait_check: Duration::from_secs(2),
            object_waits: seconds(&[2, 4, 8, 15, 15, 15]),
            object_bound: Duration::from_secs(60),
            secret_waits: seconds(&[5, 10, 20, 30]),
            secret_bound: Duration::from_secs(300),
            grant_waits: seconds(&[5, 10, 20, 30]),
            grant_bound: Duration::from_secs(300),
            stale_after: Duration::from_secs(30 * 60),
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
    SecurityDefaults,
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
            SigninFailure::Expired => "The sign-in was not finished in time. Nothing was \
                changed. Choose Set up with Microsoft to start again."
                .to_owned(),
            SigninFailure::ConditionalAccess => "Your organisation's Conditional Access rules do \
                not allow this kind of sign-in. Set ShareCraft up by hand instead, with the steps \
                below."
                .to_owned(),
            SigninFailure::SecurityDefaults => "Your organisation's security defaults block this \
                sign-in. Sign in with an account that has MFA set up, or set ShareCraft up by \
                hand below."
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
            SigninFailure::SecurityDefaults => "security_defaults",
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
            SigninFailure::ConditionalAccess
                | SigninFailure::SecurityDefaults
                | SigninFailure::UnverifiedBlocked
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
            530_035 => return SigninFailure::SecurityDefaults,
            65001 | 90094 => return SigninFailure::NeedsConsent,
            90095 => return SigninFailure::UnverifiedBlocked,
            700_016 => return SigninFailure::AppMissing,
            500_200 | 50_020 => return SigninFailure::PersonalAccount,
            _ => {}
        }
    }
    match error {
        "authorization_declined" | "access_denied" => SigninFailure::Declined,
        "expired_token" => SigninFailure::Expired,
        _ => SigninFailure::Other,
    }
}

/// The AADSTS numbers in a callback's `error_description` (`AADSTS530035: ...`). Only the
/// numbers are read, never the words around them.
#[must_use]
pub fn aadsts_codes(description: &str) -> Vec<u64> {
    description
        .match_indices("AADSTS")
        .filter_map(|(at, word)| {
            let digits: String = description
                .get(at + word.len()..)?
                .chars()
                .take_while(char::is_ascii_digit)
                .take(9)
                .collect();
            digits.parse().ok()
        })
        .collect()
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
    /// `text`, to be wiped when dropped.
    pub(crate) fn new(text: String) -> Wiped {
        Wiped(text)
    }

    /// The string, lent.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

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

// ---- the browser sign-in -----------------------------------------------------------------------

/// 32 random bytes as base64url without padding, or `None` when the system has no randomness.
fn random_text() -> Option<String> {
    let mut bytes = [0u8; RANDOM_BYTES];
    getrandom::fill(&mut bytes).ok()?;
    let text = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    wipe_bytes(&mut bytes);
    Some(text)
}

/// The SHA-256 of `text`, as base64url without padding.
fn s256(text: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(text.as_bytes()))
}

/// The SHA-256 of a sign-in's state: the key it is kept under (D118).
#[must_use]
pub fn state_hash(state: &str) -> [u8; 32] {
    Sha256::digest(state.as_bytes()).into()
}

/// One sign-in's secret parts: the PKCE verifier and its S256 challenge, the state and the nonce,
/// each 32 random bytes as base64url without padding. Its `Debug` shows nothing of them; they are
/// wiped when dropped.
pub struct Pkce {
    verifier: String,
    challenge: String,
    state: String,
    nonce: String,
}

impl Pkce {
    /// New random parts.
    ///
    /// # Errors
    /// `Other` when the system has no randomness.
    pub fn new() -> Result<Pkce, SigninFailure> {
        let (Some(verifier), Some(state), Some(nonce)) =
            (random_text(), random_text(), random_text())
        else {
            return Err(SigninFailure::Other);
        };
        Ok(Pkce {
            challenge: s256(&verifier),
            verifier,
            state,
            nonce,
        })
    }

    /// The verifier, sent only with the code to the token endpoint.
    #[must_use]
    pub fn verifier(&self) -> &str {
        &self.verifier
    }

    /// The S256 challenge of the verifier, sent in the authorize address.
    #[must_use]
    pub fn challenge(&self) -> &str {
        &self.challenge
    }

    /// The state, sent in the authorize address and given back with the code.
    #[must_use]
    pub fn state(&self) -> &str {
        &self.state
    }

    /// The nonce, sent in the authorize address and found again in the ID token.
    #[must_use]
    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    /// The verifier and the nonce, moved out to be kept until the code comes back.
    pub(crate) fn into_kept(mut self) -> (Wiped, Wiped) {
        (
            Wiped(std::mem::take(&mut self.verifier)),
            Wiped(std::mem::take(&mut self.nonce)),
        )
    }
}

impl fmt::Debug for Pkce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pkce")
            .field("verifier", &"[hidden]")
            .field("state", &"[hidden]")
            .field("nonce", &"[hidden]")
            .finish_non_exhaustive()
    }
}

impl Drop for Pkce {
    fn drop(&mut self) {
        wipe(&mut self.verifier);
        wipe(&mut self.state);
        wipe(&mut self.nonce);
    }
}

/// Microsoft's sign-in page for `scopes`, which sends the browser back to `redirect_uri` with a
/// code (D117): at `{login}/organizations/oauth2/v2.0/authorize`, with the client, `code`, the
/// redirect, the scopes, the state, the nonce, the S256 challenge and `prompt=select_account`.
///
/// # Errors
/// `Other` when the address cannot be built.
pub fn authorize_url(
    bases: &GraphBases,
    client_id: &str,
    redirect_uri: &str,
    scopes: SigninScopes,
    pkce: &Pkce,
) -> Result<Url, SigninFailure> {
    let mut url = join(
        &bases.login,
        &[DEFAULT_TENANT, "oauth2", "v2.0", "authorize"],
    )
    .map_err(|_| SigninFailure::Other)?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", &scopes.scope())
        .append_pair("state", pkce.state())
        .append_pair("nonce", pkce.nonce())
        .append_pair("code_challenge", pkce.challenge())
        .append_pair("code_challenge_method", "S256")
        .append_pair("prompt", "select_account");
    Ok(url)
}

/// Redeems the code Microsoft sent the browser back with, as a public client: the code, the
/// redirect it was sent to, the verifier and the scopes, no secret (D120). The ID token's `nonce`
/// must be `nonce`. A refresh token in the answer is never read.
///
/// # Errors
/// `Offline` when the sign-in service cannot be reached (or answers 429 or 5xx); `Other` for an
/// answer that cannot be read or whose nonce is not this sign-in's; otherwise what
/// [`failure_for`] makes of a refusal.
#[allow(clippy::too_many_arguments)]
pub async fn redeem_code(
    client: &reqwest::Client,
    bases: &GraphBases,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
    scopes: SigninScopes,
    nonce: &str,
) -> Result<AdminTokens, SigninFailure> {
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
        ("scope", &scopes.scope()),
    ]);
    let answer = token_request(client, bases, body).await?;
    if answer.transient {
        return Err(SigninFailure::Offline);
    }
    let Some(mut value) = answer.value else {
        return Err(SigninFailure::Other);
    };
    let outcome = if answer.success {
        read_tokens(&mut value, nonce)
    } else {
        let error = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Err(failure_for(error, &error_codes(&value)))
    };
    wipe_value(&mut value);
    outcome
}

// ---- sign-ins waiting for the browser ------------------------------------------------------------

/// What the callback hands a run's task.
pub(crate) enum SigninAnswer {
    /// Microsoft sent a code: with what redeeming it needs.
    Code {
        code: Wiped,
        verifier: Wiped,
        nonce: Wiped,
        redirect: String,
    },
    /// Microsoft sent an error.
    Refused(SigninFailure),
}

/// A sign-in that waits for Microsoft to send the browser back (D118).
pub(crate) struct Pending {
    /// The run it is for.
    pub(crate) run: Uuid,
    /// Who started it: only they may finish it.
    pub(crate) starter: UserId,
    /// The SharePoint host, for the sentences.
    pub(crate) host: String,
    pub(crate) verifier: Wiped,
    pub(crate) nonce: Wiped,
    /// The redirect the code is sent to, which redeeming it repeats.
    pub(crate) redirect: String,
    /// When the state stops working.
    pub(crate) expires: Instant,
    /// The run's task, waiting.
    pub(crate) answer: oneshot::Sender<SigninAnswer>,
}

/// The sign-ins waiting for the browser, in memory only, by the SHA-256 of their state. A
/// restart loses them; their runs then go stale.
#[derive(Default)]
pub(crate) struct PendingSignins {
    waiting: Mutex<HashMap<[u8; 32], Pending>>,
}

impl PendingSignins {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 32], Pending>> {
        // The map holds no invariant a panic elsewhere could break.
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `pending` under `state_hash`, and forgets every sign-in whose state has expired.
    pub(crate) fn insert(&self, state_hash: [u8; 32], pending: Pending) {
        let now = Instant::now();
        let mut waiting = self.lock();
        waiting.retain(|_, kept| kept.expires > now);
        waiting.insert(state_hash, pending);
    }

    /// Who started the sign-in with this state, while it works.
    pub(crate) fn starter_of(&self, state_hash: &[u8; 32]) -> Option<UserId> {
        let now = Instant::now();
        self.lock()
            .get(state_hash)
            .filter(|pending| pending.expires > now)
            .map(|pending| pending.starter)
    }

    /// Takes the sign-in with this state out, so it works once; `None` when there is none or its
    /// state has expired (an expired one is forgotten too).
    pub(crate) fn take(&self, state_hash: &[u8; 32]) -> Option<Pending> {
        let pending = self.lock().remove(state_hash)?;
        (pending.expires > Instant::now()).then_some(pending)
    }

    /// Forgets the sign-in of `run`, if it still waits: it was cancelled or gave up.
    pub(crate) fn forget_run(&self, run: Uuid) {
        self.lock().retain(|_, pending| pending.run != run);
    }
}

// ---- reading answers ---------------------------------------------------------------------------------

/// One answer of the token endpoint, before it is understood.
struct TokenAnswer {
    success: bool,
    /// A status that means "try again later" (429 or 5xx).
    transient: bool,
    value: Option<Value>,
}

/// Sends a token request and wipes `body` (it holds the code and the verifier) once it is sent. Network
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
/// `nonce`, `tid` and `preferred_username` are read; a `refresh_token` never is. The ID token's
/// `nonce` must be `nonce`, the one this sign-in sent.
fn read_tokens(value: &mut Value, nonce: &str) -> Result<AdminTokens, SigninFailure> {
    let access = take_string(value, "access_token").ok_or(SigninFailure::Other)?;
    let id_token = take_string(value, "id_token").ok_or(SigninFailure::Other)?;
    let mut claims = id_claims(&id_token.0).ok_or(SigninFailure::Other)?;
    drop(id_token);
    let same = take_string(&mut claims, "nonce").is_some_and(|sent| sent.0 == nonce);
    if !same {
        wipe_value(&mut claims);
        return Err(SigninFailure::Other);
    }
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
        assert!(SigninFailure::SecurityDefaults.opens_manual());
        assert!(SigninFailure::UnverifiedBlocked.opens_manual());
        assert!(!SigninFailure::NeedsConsent.opens_manual());
        for code in 53000..=53004 {
            assert_eq!(
                failure_for("invalid_grant", &[code]),
                SigninFailure::ConditionalAccess
            );
        }
        assert_eq!(
            failure_for("access_denied", &[530_035]),
            SigninFailure::SecurityDefaults
        );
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
        assert_eq!(
            failure_for("access_denied", &[65004]),
            SigninFailure::Declined
        );
        assert_eq!(failure_for("expired_token", &[]), SigninFailure::Expired);
        assert_eq!(
            failure_for("access_denied", &[53003]),
            SigninFailure::ConditionalAccess
        );
        // Every failure has a sentence and a reason word.
        for failure in [
            SigninFailure::Declined,
            SigninFailure::Expired,
            SigninFailure::ConditionalAccess,
            SigninFailure::SecurityDefaults,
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
    fn aadsts_numbers_are_read_from_a_description() {
        assert_eq!(
            aadsts_codes("AADSTS530035: Access has been blocked by security defaults."),
            vec![530_035]
        );
        assert_eq!(
            aadsts_codes("AADSTS53003 AADSTS65001: two of them"),
            vec![53003, 65001]
        );
        assert!(aadsts_codes("no number here").is_empty());
        assert!(aadsts_codes("AADSTS: none").is_empty());
        assert!(aadsts_codes("AADSTS99999999999999999999").len() <= 1);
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
        let pkce = Pkce::new().unwrap();
        let shown = format!("{pkce:?}");
        for secret in [pkce.verifier(), pkce.state(), pkce.nonce()] {
            assert!(!shown.contains(secret), "{shown}");
        }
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

    #[test]
    fn tokens_need_the_sign_ins_nonce() {
        let id_token = |claims: &str| {
            format!(
                "e30.{}.",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims)
            )
        };
        let answer = |claims: &str| {
            serde_json::json!({
                "access_token": "a",
                "id_token": id_token(claims),
                "expires_in": 60,
            })
        };
        let good = r#"{"tid":"ABC","preferred_username":"a@b","nonce":"n1"}"#;
        let tokens = read_tokens(&mut answer(good), "n1").unwrap();
        assert_eq!(tokens.tenant_id(), "abc");
        for bad in [
            r#"{"tid":"abc","nonce":"n2"}"#,
            r#"{"tid":"abc"}"#,
            r#"{"tid":"abc","nonce":7}"#,
        ] {
            assert_eq!(
                read_tokens(&mut answer(bad), "n1").unwrap_err(),
                SigninFailure::Other,
                "{bad}"
            );
        }
    }

    fn pending(run: Uuid, starter: UserId, lasts: Duration) -> Pending {
        let (answer, _) = oneshot::channel();
        Pending {
            run,
            starter,
            host: "contoso.sharepoint.com".to_owned(),
            verifier: Wiped("v".to_owned()),
            nonce: Wiped("n".to_owned()),
            redirect: "https://a/api/microsoft365/signin-callback".to_owned(),
            expires: Instant::now() + lasts,
            answer,
        }
    }

    #[test]
    fn a_waiting_sign_in_is_taken_once_until_it_expires() {
        let signins = PendingSignins::default();
        let (run, ann) = (Uuid::new_v4(), UserId(Uuid::new_v4()));
        let key = state_hash("state-1");
        assert_ne!(key, state_hash("state-2"));
        signins.insert(key, pending(run, ann, Duration::from_secs(60)));
        assert_eq!(signins.starter_of(&key), Some(ann));
        assert!(signins.take(&key).is_some_and(|p| p.run == run));
        assert!(signins.take(&key).is_none(), "a state works once");
        assert_eq!(signins.starter_of(&key), None);

        // An expired one is neither shown nor given.
        signins.insert(key, pending(run, ann, Duration::ZERO));
        assert_eq!(signins.starter_of(&key), None);
        assert!(signins.take(&key).is_none());

        // Forgetting a run forgets its sign-in only.
        let other = Uuid::new_v4();
        signins.insert(key, pending(run, ann, Duration::from_secs(60)));
        signins.insert(
            state_hash("b"),
            pending(other, ann, Duration::from_secs(60)),
        );
        signins.forget_run(run);
        assert!(signins.take(&key).is_none());
        assert!(signins.take(&state_hash("b")).is_some());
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
