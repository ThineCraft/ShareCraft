//! Signing in with a work or school Microsoft account: the administrator's settings, what the
//! sign-in page is told, and the sign-in itself. The client secret is written to the secret
//! store and never comes back.
//!
//! A sign-in is two navigations of the browser. [`start`] makes the state, nonce, PKCE verifier
//! and a value only this browser holds (the binding cookie), keeps them for 10 minutes and sends
//! the browser to Microsoft. [`callback`] is where Microsoft sends it back: the state is taken
//! once, the binding cookie must match it, the code is redeemed and the ID token checked before
//! a session starts. Every answer of the two is a redirect, and a failed one names only a reason
//! code, never anything Microsoft said.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Instant;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, LOCATION, REFERRER_POLICY, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use records::{
    MicrosoftSignInError, MicrosoftSigninChange, MicrosoftSigninSettings, NewEvent,
    PendingMicrosoftSignin, SecretChange, SessionToken,
};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use time::{Date, Duration, OffsetDateTime};
use uuid::Uuid;

use super::nodes::rfc3339;
use super::session::record_lock;
use super::settings::{admin_only, graph_bases, parse_expiry};
use super::{ApiError, JsonBody};
use crate::AppState;
use crate::auth::{Signed, Throttle, session_cookie};
use crate::deployment::{Deployment, Source};
use crate::entra::{
    Expected, Refusal, USER_ROLE, authorize_url, check_id_token, issuer, redeem, token_kid,
};
use crate::graph::http_client;
use crate::graph_auth::is_guid;
use crate::graph_signin::{Wiped, random_text, s256, state_hash, wipe_bytes};

/// What the client secret is sealed for in the secret store.
pub(crate) const SECRET_CONTEXT: &[u8] = b"sharecraft microsoft sign-in client secret";
/// The cookie (before [`Deployment::named_cookie`]) that asks for a quiet sign-in: one the
/// person did not have to ask for.
pub(crate) const QUIET_COOKIE: &str = "sharecraft_ms";
/// What the name of a cookie that ties a sign-in to the browser that started it begins with
/// (before [`Deployment::named_cookie`]); see [`binding_cookie`].
pub(crate) const BINDING_COOKIE: &str = "sharecraft_ms_signin";
/// How long the quiet-return cookie lasts, in seconds: 400 days, the most browsers keep one.
const QUIET_SECONDS: u32 = 400 * 24 * 60 * 60;
/// How long a person has at Microsoft.
const PENDING_LASTS: Duration = Duration::minutes(10);
/// What a waiting sign-in's verifier and nonce are sealed for.
const PENDING_CONTEXT: &[u8] = b"sharecraft microsoft sign-in pending";
/// The most characters of `next`.
const MAX_NEXT: usize = 2048;
/// The path Microsoft sends the browser back to.
const CALLBACK: &str = "/api/auth/microsoft/callback";
/// The session length until an administrator sets one, in hours.
const DEFAULT_SESSION_HOURS: i32 = 12;
/// The longest a session may be set to, in hours.
const MAX_SESSION_HOURS: i64 = 720;
/// The longest a client secret may be.
const MAX_CLIENT_SECRET: usize = 512;
/// How long before its date the secret is called expiring, in days.
const WARNING_DAYS: i64 = 30;

/// `PUT /api/settings/microsoft-signin`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
    enabled: bool,
    tenant_id: String,
    client_id: String,
    /// Wiped when the request is done with it, however it ends.
    #[serde(default, deserialize_with = "wiped")]
    client_secret: Option<Wiped>,
    secret_expires: Option<String>,
    session_hours: i64,
}

fn wiped<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Wiped>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.map(Wiped::new))
}

/// The settings, when Microsoft sign-in is offered: on, with tenant, client and secret saved.
///
/// # Errors
/// `503 unavailable` when the database cannot be read.
pub(crate) async fn active_settings(
    state: &AppState,
) -> Result<Option<MicrosoftSigninSettings>, ApiError> {
    Ok(saved_settings(state).await?.filter(is_active))
}

async fn saved_settings(state: &AppState) -> Result<Option<MicrosoftSigninSettings>, ApiError> {
    state
        .db()
        .microsoft_signin_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))
}

fn is_active(settings: &MicrosoftSigninSettings) -> bool {
    settings.enabled && settings.secret.is_some()
}

/// The address Microsoft sends the browser back to, as it is registered in Entra.
pub(crate) fn redirect_uri(state: &AppState) -> String {
    redirect_for(state.deployment(), state.config().addr.port())
}

fn redirect_for(deployment: &Deployment, port: u16) -> String {
    match deployment.production() {
        Some(production) => format!("{}{CALLBACK}", production.public.origin()),
        None => format!("http://localhost:{port}{CALLBACK}"),
    }
}

/// The date the saved secret runs out, when that is within 30 days or past.
pub(super) fn expiring(settings: &MicrosoftSigninSettings, today: Date) -> Option<Date> {
    settings.secret?;
    settings
        .secret_expires
        .filter(|date| (*date - today).whole_days() <= WARNING_DAYS)
}

/// The settings as answered. Never the secret.
async fn settings_out(state: &AppState) -> Result<Value, ApiError> {
    let saved = saved_settings(state).await?;
    let saved = saved.as_ref();
    let today = OffsetDateTime::now_utc().date();
    Ok(json!({
        "enabled": saved.is_some_and(|s| s.enabled),
        "active": saved.is_some_and(is_active),
        "tenant_id": saved.map(|s| s.tenant_id),
        "client_id": saved.map(|s| s.client_id),
        "secret_saved": saved.is_some_and(|s| s.secret.is_some()),
        "secret_expires": saved.and_then(|s| s.secret_expires).map(|d| d.to_string()),
        "secret_expiring": saved.is_some_and(|s| expiring(s, today).is_some()),
        "session_hours": saved.map_or(DEFAULT_SESSION_HOURS, |s| s.session_hours),
        "redirect_uri": redirect_uri(state),
        "app_role": USER_ROLE,
        "last_outcome": saved.and_then(|s| s.last_outcome.clone()),
        "last_outcome_at": rfc3339(saved.and_then(|s| s.last_outcome_at)),
    }))
}

/// `GET /api/settings/microsoft-signin`: how Microsoft sign-in is set up, for administrators.
pub(crate) async fn show(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    Ok(Json(settings_out(&state).await?))
}

/// A GUID as typed, in lower case. `common`, `organizations` and `consumers` are not GUIDs.
fn guid(text: &str) -> Result<(String, Uuid), ApiError> {
    let text = text.trim().to_ascii_lowercase();
    if !is_guid(&text) {
        return Err(ApiError::MicrosoftSigninInvalid);
    }
    let id = Uuid::parse_str(&text).map_err(|_| ApiError::MicrosoftSigninInvalid)?;
    Ok((text, id))
}

/// `PUT /api/settings/microsoft-signin {enabled, tenant_id, client_id, client_secret?,
/// secret_expires?, session_hours}`: saves the settings, for administrators. When they turn
/// sign-in on, Microsoft is asked for the tenant's signing keys first, so that a wrong tenant ID
/// is refused and nothing kept; turning it off saves whether or not Microsoft answers.
/// Without a new secret the saved one stays; a replaced one is forgotten once the row has
/// committed. Recorded as `settings.microsoft_signin`, without the secret. Answers like `GET`.
pub(crate) async fn change(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(change): JsonBody<Change>,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    let (tenant, tenant_id) = guid(&change.tenant_id)?;
    let (_, client_id) = guid(&change.client_id)?;
    let session_hours = i32::try_from(change.session_hours)
        .ok()
        .filter(|_| (1..=MAX_SESSION_HOURS).contains(&change.session_hours))
        .ok_or(ApiError::MicrosoftSigninInvalid)?;
    let secret_expires = parse_expiry(change.secret_expires.as_deref())
        .map_err(|_| ApiError::MicrosoftSigninInvalid)?;
    if change
        .client_secret
        .as_ref()
        .is_some_and(|s| s.as_str().is_empty() || s.as_str().len() > MAX_CLIENT_SECRET)
    {
        return Err(ApiError::MicrosoftSigninInvalid);
    }
    if change.enabled
        && change.client_secret.is_none()
        && saved_settings(&state)
            .await?
            .and_then(|s| s.secret)
            .is_none()
    {
        return Err(ApiError::MicrosoftSigninIncomplete);
    }

    if change.enabled {
        let bases = graph_bases(&state)?;
        let client = http_client().map_err(|_| ApiError::Unavailable)?;
        state
            .entra_keys()
            .check_tenant(&client, &bases, &tenant)
            .await
            .map_err(|_| ApiError::MicrosoftSigninCheckFailed)?;
    }

    let db = state.db();
    let stored = match &change.client_secret {
        Some(secret) => Some(
            state
                .secret_store()
                .put(db, secret.as_str().as_bytes(), SECRET_CONTEXT)
                .await
                .map_err(|e| ApiError::secret(&e))?,
        ),
        None => None,
    };
    let saved = db
        .put_microsoft_signin_settings(
            signed.session.user.id,
            &MicrosoftSigninChange {
                enabled: change.enabled,
                tenant_id,
                client_id,
                // Which secret is kept is settled by the save itself: one read here could be
                // another save's by now.
                secret: stored.map_or(SecretChange::Keep, SecretChange::Set),
                secret_expires,
                session_hours,
            },
        )
        .await;
    match saved {
        Ok(Some(replaced)) => state.secret_store().forget(db, replaced).await,
        Ok(None) => {}
        Err(e) => {
            // The row did not commit: the secret just kept is not wanted.
            if let Some(stored) = stored {
                state.secret_store().forget(db, stored).await;
            }
            return Err(ApiError::unavailable(&e));
        }
    }
    Ok(Json(settings_out(&state).await?))
}

/// The value of the request's cookie `name`.
fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(found, value)| (found == name).then_some(value))
}

/// The binding cookie of the sign-in whose state hashes to `state_hash`. Each sign-in has its
/// own name, so that several started at once in one browser do not overwrite each other's. The
/// suffix is no secret: the cookie's value is.
fn binding_cookie(state_hash: &[u8; 32]) -> String {
    let suffix: String = state_hash
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{BINDING_COOKIE}_{suffix}")
}

/// The `Set-Cookie` of one of this module's cookies.
fn set_cookie(deployment: &Deployment, base: &str, value: &str, seconds: u32) -> String {
    format!(
        "{}={value}; {}; Max-Age={seconds}",
        deployment.named_cookie(base),
        deployment.cookie_attributes()
    )
}

/// The `Set-Cookie` that removes the quiet-return cookie.
pub(crate) fn cleared_quiet_cookie(deployment: &Deployment) -> String {
    set_cookie(deployment, QUIET_COOKIE, "", 0)
}

/// `next` when it is a path on this site, else `/`. It must start with one `/`, hold no
/// backslash or control character, and still not name another host once percent-decoded or once
/// its dot segments are gone.
pub(crate) fn safe_next(next: Option<&str>) -> String {
    next.filter(|next| is_same_site(next))
        .unwrap_or("/")
        .to_owned()
}

fn is_same_site(next: &str) -> bool {
    let decoded = percent_decoded(next.as_bytes());
    next.chars().count() <= MAX_NEXT
        && next.starts_with('/')
        && !next.starts_with("//")
        && !next.contains('\\')
        && !next.chars().any(char::is_control)
        && !decoded.starts_with(b"//")
        && !decoded.starts_with(b"/\\")
        && resolves_to_one_slash(next)
}

/// Whether the path a browser makes of `next` still starts with one slash: removing the dot
/// segments of `/..//host` leaves `//host`.
fn resolves_to_one_slash(next: &str) -> bool {
    Url::parse("http://localhost/")
        .and_then(|base| base.join(next))
        .is_ok_and(|url| !url.path().starts_with("//"))
}

/// `text` with each `%XX` turned into its byte; anything else is left as it is.
fn percent_decoded(text: &[u8]) -> Vec<u8> {
    let digit = |byte: u8| char::from(byte).to_digit(16);
    let mut decoded = Vec::with_capacity(text.len());
    let mut rest = text;
    while let [first, tail @ ..] = rest {
        if *first == b'%'
            && let [high, low, after @ ..] = tail
            && let (Some(high), Some(low)) = (digit(*high), digit(*low))
            && let Ok(byte) = u8::try_from(high * 16 + low)
        {
            decoded.push(byte);
            rest = after;
        } else {
            decoded.push(*first);
            rest = tail;
        }
    }
    decoded
}

/// `text` with every byte `keep` does not allow written as `%XX`.
fn percent_encoded(text: &str, keep: fn(u8) -> bool) -> String {
    text.bytes()
        .map(|byte| {
            if keep(byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// The sign-in page, told why a sign-in did not happen and where the person was going.
fn sign_in_page(reason: &str, next: Option<&str>) -> String {
    let unreserved = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte);
    let mut page = format!("/signin.html?microsoft={reason}");
    if let Some(next) = next {
        page.push_str("&next=");
        page.push_str(&percent_encoded(next, unreserved));
    }
    page
}

/// A `302` that is not cached and says nothing of where it came from.
fn redirect(location: &str, cookies: &[String]) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if let Ok(location) = HeaderValue::from_str(location) {
        headers.insert(LOCATION, location);
    }
    for cookie in cookies {
        if let Ok(cookie) = HeaderValue::from_str(cookie) {
            headers.append(SET_COOKIE, cookie);
        }
    }
    response
}

/// The address the request came from.
fn client_address(source: Option<Extension<Source>>) -> IpAddr {
    source.map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |s| s.0.client_ip)
}

/// The query of `start`. Any other `prompt` than `none` is ignored.
#[derive(Default, Deserialize)]
pub(crate) struct StartQuery {
    next: Option<String>,
    prompt: Option<String>,
}

/// `GET /api/auth/microsoft/start?next=&prompt=none`: sends the browser to Microsoft's sign-in
/// page. A request another site made the browser send, an address with too many failed sign-ins
/// or too many starts, and everyone while Microsoft sign-in is off, is sent to the sign-in page
/// instead: told nothing when the sign-in was a quiet one, since the person did not ask for it.
pub(crate) async fn start(
    State(state): State<AppState>,
    source: Option<Extension<Source>>,
    headers: HeaderMap,
    query: Result<Query<StartQuery>, QueryRejection>,
) -> Response {
    let query = query.map(|Query(query)| query).unwrap_or_default();
    let next = safe_next(query.next.as_deref());
    let quiet = query.prompt.as_deref() == Some("none");
    let refused = |reason: Reason, next: &str| {
        let page = if quiet {
            sign_in_page(Reason::Quiet.code(), Some(next))
        } else {
            sign_in_page(reason.code(), None)
        };
        redirect(&page, &[])
    };
    // Or any page on the web could fill the waiting sign-ins through its visitors' browsers.
    // Before anything is counted, so that it cannot use up the address's budget either.
    if headers
        .get("sec-fetch-site")
        .is_some_and(|site| site.as_bytes() == b"cross-site")
    {
        return refused(Reason::Failed, &next);
    }
    let address = Throttle::address_key(client_address(source));
    let now = Instant::now();
    // Every start counts towards the address's budget, whatever comes of it.
    if !state.start_throttle().try_count(&address, now) {
        return refused(Reason::Busy, &next);
    }
    // Held while this runs; starting is not itself a failed sign-in.
    let Some(_attempt) = state.address_throttle().try_begin(&address, now) else {
        return refused(Reason::Failed, &next);
    };
    match begin(&state, address.clone(), next.clone(), quiet).await {
        Some((authorize, binding)) => redirect(&authorize, &[binding]),
        None => refused(Reason::Failed, &next),
    }
}

/// Keeps a new sign-in and answers Microsoft's address for it and the binding cookie. `None`
/// when Microsoft sign-in is off, or it could not be kept (which is logged).
async fn begin(
    state: &AppState,
    address: String,
    next: String,
    quiet: bool,
) -> Option<(String, String)> {
    let settings = active_settings(state).await.ok()??;
    let bases = graph_bases(state).ok()?;
    let sent_state = random_text()?;
    let nonce = Wiped::new(random_text()?);
    let verifier = Wiped::new(random_text()?);
    let binding = Wiped::new(random_text()?);
    let authorize = authorize_url(
        &bases,
        &settings.tenant_id.to_string(),
        &settings.client_id.to_string(),
        &redirect_uri(state),
        &sent_state,
        nonce.as_str(),
        &s256(verifier.as_str()),
        quiet,
    )
    .ok()?;
    // Both are base64url, so neither holds the line break between them.
    let mut plain = [verifier.as_str(), nonce.as_str()].join("\n").into_bytes();
    let sealed = state.secret_store().seal_local(&plain, PENDING_CONTEXT);
    wipe_bytes(&mut plain);
    let sealed = sealed.map_err(|e| ApiError::secret(&e)).ok()?;
    let pending = PendingMicrosoftSignin {
        state_hash: state_hash(&sent_state),
        binding_hash: state_hash(binding.as_str()),
        address,
        sealed,
        next,
        quiet,
        expires_at: OffsetDateTime::now_utc() + PENDING_LASTS,
    };
    state
        .db()
        .put_microsoft_signin(&pending)
        .await
        .map_err(|e| ApiError::unavailable(&e))
        .ok()?;
    let seconds = u32::try_from(PENDING_LASTS.whole_seconds()).ok()?;
    let cookie = set_cookie(
        state.deployment(),
        &binding_cookie(&pending.state_hash),
        binding.as_str(),
        seconds,
    );
    Some((authorize.into(), cookie))
}

/// The query of `callback`. Microsoft's description of an error is never read. No `Debug`: it
/// holds the code.
#[derive(Default, Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Why a sign-in did not happen: the code the sign-in page is given.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reason {
    NotAllowed,
    Expired,
    Failed,
    AccountExists,
    Disabled,
    /// The address has started too many sign-ins lately.
    Busy,
    /// A sign-in nobody asked for came back without one; the page says nothing.
    Quiet,
}

impl Reason {
    fn code(self) -> &'static str {
        match self {
            Reason::NotAllowed => "not_allowed",
            Reason::Expired => "expired",
            Reason::Failed => "failed",
            Reason::AccountExists => "account_exists",
            Reason::Disabled => "disabled",
            Reason::Busy => "busy",
            Reason::Quiet => "quiet",
        }
    }
}

impl From<Refusal> for Reason {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NotAllowed => Reason::NotAllowed,
            Refusal::Failed => Reason::Failed,
        }
    }
}

/// A refused callback, and where the person was going when that is known to be this browser's.
struct Refused {
    reason: Reason,
    next: Option<String>,
    /// Whether the state named a sign-in that was waiting. Anyone can send one that does not.
    waiting: bool,
}

/// A sign-in that worked.
struct SignedIn {
    token: SessionToken,
    lifetime: Duration,
    next: String,
}

/// `GET /api/auth/microsoft/callback?code&state` (or `?error&state`): Microsoft sending the
/// browser back. A sign-in that works sets the session and quiet-return cookies and goes on to
/// where the person was going; anything else goes to the sign-in page with a reason. A quiet
/// sign-in that Microsoft would not complete, or that came back without its binding cookie, is
/// nothing more than that. Every other refusal is recorded as `sign_in.microsoft_refused` and
/// counts against the address as a failed sign-in, and is noted as the last outcome when it was
/// for a sign-in that was waiting. The sign-in's own binding cookie is cleared either way, and
/// the quiet-return cookie when trying again quietly could only be refused again.
pub(crate) async fn callback(
    State(state): State<AppState>,
    source: Option<Extension<Source>>,
    headers: HeaderMap,
    query: Result<Query<CallbackQuery>, QueryRejection>,
) -> Response {
    let client = client_address(source);
    let address = Throttle::address_key(client);
    let query = query.map(|Query(query)| query).unwrap_or_default();
    // Only this sign-in's cookie: others may be on their way back in the same browser.
    let cleared: Vec<String> = query
        .state
        .as_deref()
        .map(|sent| binding_cookie(&state_hash(sent)))
        .map(|name| set_cookie(state.deployment(), &name, "", 0))
        .into_iter()
        .collect();
    let Some(attempt) = state.address_throttle().try_begin(&address, Instant::now()) else {
        return redirect(&sign_in_page(Reason::Failed.code(), None), &cleared);
    };
    match finish(&state, &headers, query).await {
        Ok(signed_in) => {
            drop(attempt);
            note_outcome(&state, "ok").await;
            let deployment = state.deployment();
            let mut cookies = vec![
                session_cookie(deployment, &signed_in.token, signed_in.lifetime),
                set_cookie(deployment, QUIET_COOKIE, "1", QUIET_SECONDS),
            ];
            cookies.extend(cleared);
            let next = percent_encoded(&signed_in.next, |byte| byte.is_ascii_graphic());
            redirect(&next, &cookies)
        }
        Err(Refused {
            reason,
            next,
            waiting,
        }) => {
            if reason != Reason::Quiet {
                if waiting {
                    note_outcome(&state, reason.code()).await;
                }
                state.events().emit(NewEvent {
                    kind: "sign_in.microsoft_refused",
                    actor: None,
                    subject: None,
                    document: None,
                    node: None,
                    detail: json!({ "reason": reason.code(), "address": client.to_string() }),
                });
                if attempt.failed(Instant::now()) {
                    record_lock(&state, "address", None, client);
                }
            }
            let mut cookies = cleared;
            if matches!(
                reason,
                Reason::NotAllowed | Reason::AccountExists | Reason::Disabled
            ) {
                cookies.push(cleared_quiet_cookie(state.deployment()));
            }
            redirect(&sign_in_page(reason.code(), next.as_deref()), &cookies)
        }
    }
}

/// Keeps how the sign-in ended for the settings page; a failure to is logged only.
async fn note_outcome(state: &AppState, outcome: &str) {
    if let Err(e) = state.db().note_microsoft_outcome(outcome).await {
        eprintln!("sharecraft-server: database failure: {e}");
    }
}

/// Takes the sign-in this answer is for, checks it is this browser's, and signs the person in.
async fn finish(
    state: &AppState,
    headers: &HeaderMap,
    query: CallbackQuery,
) -> Result<SignedIn, Refused> {
    let unknown = |reason| Refused {
        reason,
        next: None,
        waiting: false,
    };
    let code = query.code.map(Wiped::new);
    let sent_state = query.state.ok_or_else(|| unknown(Reason::Expired))?;
    let sent_hash = state_hash(&sent_state);
    let pending = state
        .db()
        .take_microsoft_signin(&sent_hash, OffsetDateTime::now_utc())
        .await
        .map_err(|e| {
            ApiError::unavailable(&e);
            unknown(Reason::Failed)
        })?
        .ok_or_else(|| unknown(Reason::Expired))?;
    let cookie = state.deployment().named_cookie(&binding_cookie(&sent_hash));
    if cookie_value(headers, &cookie).is_none_or(|value| state_hash(value) != pending.binding_hash)
    {
        return Err(Refused {
            // Nobody asked for a quiet one, so nobody is told and nothing counts.
            reason: if pending.quiet {
                Reason::Quiet
            } else {
                Reason::Expired
            },
            next: None,
            waiting: true,
        });
    }
    let refused = |reason| Refused {
        reason,
        next: Some(pending.next.clone()),
        waiting: true,
    };
    if query.error.is_some() {
        let quietly = if pending.quiet {
            Reason::Quiet
        } else {
            Reason::Failed
        };
        return Err(refused(quietly));
    }
    let code = code.ok_or_else(|| refused(Reason::Failed))?;
    let (token, lifetime) = sign_in(state, &pending, &code).await.map_err(refused)?;
    Ok(SignedIn {
        token,
        lifetime,
        next: pending.next,
    })
}

/// Bytes that hold a secret, as a string that wipes itself.
fn secret_text(bytes: Vec<u8>) -> Result<Wiped, Reason> {
    String::from_utf8(bytes).map(Wiped::new).map_err(|e| {
        wipe_bytes(&mut e.into_bytes());
        Reason::Failed
    })
}

/// Redeems the code, checks the ID token and starts a session for who it names.
async fn sign_in(
    state: &AppState,
    pending: &PendingMicrosoftSignin,
    code: &Wiped,
) -> Result<(SessionToken, Duration), Reason> {
    let settings = active_settings(state)
        .await
        .map_err(|_| Reason::Failed)?
        .ok_or(Reason::Failed)?;
    let bases = graph_bases(state).map_err(|_| Reason::Failed)?;
    let store = state.secret_store();
    let unreadable = |e| {
        ApiError::secret(&e);
        Reason::Failed
    };
    let plain = secret_text(
        store
            .open_local(&pending.sealed, PENDING_CONTEXT)
            .map_err(unreadable)?,
    )?;
    let (verifier, nonce) = plain.as_str().split_once('\n').ok_or(Reason::Failed)?;
    let secret = settings.secret.ok_or(Reason::Failed)?;
    let secret = secret_text(
        store
            .get(state.db(), secret, SECRET_CONTEXT)
            .await
            .map_err(unreadable)?
            .ok_or(Reason::Failed)?,
    )?;

    let client = http_client().map_err(|_| Reason::Failed)?;
    let tenant = settings.tenant_id.to_string();
    let client_id = settings.client_id.to_string();
    let id_token = redeem(
        &client,
        &bases,
        &tenant,
        &client_id,
        secret.as_str(),
        code.as_str(),
        &redirect_uri(state),
        verifier,
    )
    .await?;
    let kid = token_kid(id_token.as_str())?;
    let key = state
        .entra_keys()
        .key(&client, &bases, &tenant, &kid)
        .await?;
    let expected = Expected {
        issuer: issuer(&bases, &tenant)?,
        client_id,
        tenant_id: tenant,
        nonce: Wiped::new(nonce.to_owned()),
    };
    let identity = check_id_token(
        id_token.as_str(),
        &key,
        &expected,
        OffsetDateTime::now_utc(),
    )?;

    let lifetime = Duration::hours(i64::from(settings.session_hours));
    match state.db().sign_in_microsoft(&identity, lifetime).await {
        Ok((_, token, _)) => Ok((token, lifetime)),
        Err(MicrosoftSignInError::AccountExists) => Err(Reason::AccountExists),
        Err(MicrosoftSignInError::Disabled) => Err(Reason::Disabled),
        Err(MicrosoftSignInError::InvalidEmail) => Err(Reason::Failed),
        Err(MicrosoftSignInError::Db(e)) => {
            ApiError::unavailable(&e);
            Err(Reason::Failed)
        }
    }
}

/// `GET /api/auth/microsoft`: what the sign-in page is told, signed in or not. `enabled`: offer
/// Microsoft sign-in. `quiet`: try it without asking, because this browser used it before.
pub(crate) async fn offered(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let enabled = active_settings(&state).await?.is_some();
    let cookie = state.deployment().named_cookie(QUIET_COOKIE);
    let quiet = enabled && cookie_value(&headers, &cookie).is_some();
    Ok(Json(json!({ "enabled": enabled, "quiet": quiet })))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn redirect_address_follows_the_deployment() {
        let production =
            Deployment::production_for_tests("https://share.example.com", "127.0.0.1").unwrap();
        assert_eq!(
            redirect_for(&production, 8787),
            "https://share.example.com/api/auth/microsoft/callback"
        );
        assert_eq!(
            redirect_for(&Deployment::Development, 8787),
            "http://localhost:8787/api/auth/microsoft/callback"
        );
    }

    #[test]
    fn the_client_secret_is_held_wiped_from_the_start() {
        let change: Change = serde_json::from_value(json!({
            "enabled": true, "tenant_id": "t", "client_id": "c",
            "client_secret": "made-up", "session_hours": 12,
        }))
        .unwrap();
        let held: Option<&Wiped> = change.client_secret.as_ref();
        assert_eq!(held.map(Wiped::as_str), Some("made-up"));
        for absent in [json!(null), json!("")] {
            let change: Change = serde_json::from_value(json!({
                "enabled": true, "tenant_id": "t", "client_id": "c",
                "client_secret": absent, "session_hours": 12,
            }))
            .unwrap();
            assert_eq!(change.client_secret.is_some(), absent.is_string());
        }
    }

    #[test]
    fn a_cookie_is_found_only_by_its_whole_name() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "a=1; __Host-sharecraft_ms=1".parse().unwrap(),
        );
        assert_eq!(cookie_value(&headers, "__Host-sharecraft_ms"), Some("1"));
        assert_eq!(cookie_value(&headers, "sharecraft_ms"), None);
    }

    #[test]
    fn cookies_are_prefixed_and_secure_in_production() {
        let production =
            Deployment::production_for_tests("https://share.example.com", "127.0.0.1").unwrap();
        let mut hash = [0; 32];
        hash[..9].copy_from_slice(&[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xff]);
        assert_eq!(
            set_cookie(&production, &binding_cookie(&hash), "v", 600),
            "__Host-sharecraft_ms_signin_0123456789abcdef=v; Secure; HttpOnly; SameSite=Lax; \
             Path=/; Max-Age=600"
        );
        assert_eq!(
            cleared_quiet_cookie(&production),
            "__Host-sharecraft_ms=; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
        );
    }

    #[test]
    fn next_never_reads_as_another_host_once_dot_segments_go() {
        for bad in [
            "/..//evil.example",
            "/.//evil.example",
            "/%2e%2e//evil.example",
            "/%2F%2Fevil.example",
            "/a/..//evil.example",
        ] {
            assert_eq!(safe_next(Some(bad)), "/", "{bad:?}");
        }
        for good in ["/a/../b", "/a/./b?c=//d#//e"] {
            assert_eq!(safe_next(Some(good)), good);
        }
    }

    #[test]
    fn next_stays_on_this_site() {
        for bad in [
            "",
            "sites",
            "//evil.example",
            "/\\evil.example",
            "/a\\b",
            "https://evil.example",
            "/%2F%2Fevil",
            "/%2fevil",
            "/%5cevil",
            "/a\n",
            "/\t/evil",
        ] {
            assert_eq!(safe_next(Some(bad)), "/", "{bad:?}");
        }
        for good in ["/", "/sites/x?y=1#z", "/a%2F%2Fb", "/100%", "/%zz"] {
            assert_eq!(safe_next(Some(good)), good);
        }
        assert_eq!(safe_next(None), "/");
        let most = format!("/{}", "é".repeat(MAX_NEXT - 1));
        assert_eq!(safe_next(Some(&most)), most);
        assert_eq!(safe_next(Some(&format!("{most}a"))), "/");
    }
}
