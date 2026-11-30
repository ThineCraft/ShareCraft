//! The one-time setup command: an administrator makes a code, a PowerShell session that presents
//! it registers the ShareCraft Setup client in the administrator's Microsoft tenant, and posts the
//! client's id back. Two routes are for administrators (make, look at the latest); two are public
//! and take only the code (fetch the script, post the ids).
//!
//! The code is 32 random bytes as 43 base64url characters and is answered once, by the route that
//! makes it. Only its SHA-256 hash is stored. Nothing here echoes a submitted value in an error,
//! and the served script gets the origin and the code as single-quoted strings with quotes
//! doubled.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use records::{CommandState, NewEvent, UseOutcome};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::graph_signin::{CALLBACK_PATH, setup_command_allowed};
use super::settings::{admin_only, record, tenant_event};
use super::{ApiError, JsonBody};
use crate::AppState;
use crate::auth::Signed;

/// The helper script, built in.
const SCRIPT: &str = include_str!("../../../../scripts/register-sharecraft-setup.ps1");

/// How long a code works.
const CODE_LIFETIME: Duration = Duration::minutes(15);
/// The bytes of randomness in a code.
const CODE_BYTES: usize = 32;
/// The longest origin kept (the table's limit is 300).
const MAX_ORIGIN: usize = 300;

/// What a code that is unknown, used, voided or expired is answered with: a script that writes
/// this and changes nothing.
const EXPIRED_SCRIPT: &str = "Write-Host 'This setup command has expired or was already used. \
     Make a new one in ShareCraft.'\n";

/// `POST /api/settings/microsoft365/setup-commands`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MakeCommand {
    origin: String,
}

/// `GET /api/microsoft365/setup-script/{code}`.
#[derive(Deserialize)]
pub(crate) struct ScriptQuery {
    download: Option<String>,
}

/// `POST /api/microsoft365/setup-script/{code}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClientIds {
    client_id: String,
    tenant_id: String,
    /// The sign-in callback the script registered: the command's origin and
    /// [`CALLBACK_PATH`] (D115).
    redirect_uri: String,
}

fn rfc3339(at: OffsetDateTime) -> Option<String> {
    at.format(&time::format_description::well_known::Rfc3339)
        .ok()
}

/// The origin as it is kept: `http` or `https`, a host, an optional port, nothing else. One
/// trailing slash is dropped. `None` for anything else, quotes and control characters included.
fn clean_origin(text: &str) -> Option<String> {
    let (scheme, rest) = if let Some(rest) = text.strip_prefix("http://") {
        ("http", rest)
    } else {
        let rest = text.strip_prefix("https://")?;
        ("https", rest)
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = match authority.strip_prefix('[') {
        Some(inner) => {
            let (address, after) = inner.split_once(']')?;
            let port = match after {
                "" => None,
                _ => Some(after.strip_prefix(':')?),
            };
            let ok = !address.is_empty()
                && address.contains(':')
                && address.chars().all(|c| c.is_ascii_hexdigit() || c == ':');
            if !ok {
                return None;
            }
            (format!("[{}]", address.to_ascii_lowercase()), port)
        }
        None => {
            let (host, port) = match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            };
            let ok = !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
            if !ok {
                return None;
            }
            (host.to_ascii_lowercase(), port)
        }
    };
    let port = match port {
        None => String::new(),
        Some(port) => {
            let ok = !port.is_empty()
                && port.len() <= 5
                && port.chars().all(|c| c.is_ascii_digit())
                && port.parse::<u32>().is_ok_and(|n| (1..=65535).contains(&n));
            if !ok {
                return None;
            }
            format!(":{port}")
        }
    };
    let origin = format!("{scheme}://{host}{port}");
    (origin.len() <= MAX_ORIGIN).then_some(origin)
}

/// `text` as an origin Microsoft sends sign-ins back to (D121): a clean origin (`400
/// bad_origin` otherwise) that is `https`, or `http` on `localhost` or `127.0.0.1` (`400
/// origin_not_https` otherwise).
pub(crate) fn returnable_origin(text: &str) -> Result<String, ApiError> {
    let origin = clean_origin(text).ok_or(ApiError::BadOrigin)?;
    if let Some(authority) = origin.strip_prefix("http://") {
        let host = authority
            .rsplit_once(':')
            .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
            .map_or(authority, |(host, _)| host);
        if host != "localhost" && host != "127.0.0.1" {
            return Err(ApiError::OriginNotHttps);
        }
    }
    Ok(origin)
}

/// A new code: 43 base64url characters, or `None` when the system has no randomness.
fn new_code() -> Option<String> {
    let mut bytes = [0u8; CODE_BYTES];
    getrandom::fill(&mut bytes).ok()?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn hash_of(code: &str) -> [u8; 32] {
    Sha256::digest(code.as_bytes()).into()
}

/// `text` as the inside of a single-quoted PowerShell string: quotes doubled.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        out.push(c);
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
    }
    out
}

/// The served script: the helper in a script block, called with the origin and the code.
fn wrapped_script(origin: &str, code: &str) -> String {
    format!(
        "& {{\n{}\n}} -ShareCraft '{}' -Code '{}'\n",
        SCRIPT.trim_end(),
        quoted(origin),
        quoted(code)
    )
}

fn script_answer(text: String, download: bool) -> Response {
    let mut response = (
        [
            (CONTENT_TYPE, "text/plain; charset=utf-8"),
            (CACHE_CONTROL, "no-store"),
        ],
        text,
    )
        .into_response();
    if download {
        response.headers_mut().insert(
            CONTENT_DISPOSITION,
            axum::http::HeaderValue::from_static("attachment; filename=\"sharecraft-setup.ps1\""),
        );
    }
    response
}

/// `POST /api/settings/microsoft365/setup-commands`: makes a code, for administrators. `403`
/// when the environment fixes or hides the setup client, `400 bad_origin` for an origin that is
/// not a bare http or https origin, `400 origin_not_https` for plain http on a host other than
/// this computer, which Microsoft cannot send sign-ins back to (D121). Answers `{code,
/// expires_at, script_url, windows, pwsh, download_url}`: the only time the code is answered. A
/// code made earlier and not used is void from now on. Recorded as `graph_setup_command.made`
/// (never the code).
pub(crate) async fn make_command(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(body): JsonBody<MakeCommand>,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    if !setup_command_allowed(&state) {
        return Err(ApiError::Forbidden);
    }
    let origin = returnable_origin(&body.origin)?;
    let code = new_code().ok_or_else(|| {
        eprintln!("sharecraft-server: no randomness for a setup command");
        ApiError::Unavailable
    })?;
    let actor = signed.session.user.id;
    let command = state
        .db()
        .make_setup_command(
            &hash_of(&code),
            &origin,
            actor,
            OffsetDateTime::now_utc(),
            CODE_LIFETIME,
        )
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    record(
        &state,
        tenant_event(
            "graph_setup_command.made",
            actor,
            json!({ "origin": origin, "expires_at": rfc3339(command.expires_at) }),
        ),
    )
    .await;
    let script_url = format!("{origin}/api/microsoft365/setup-script/{code}");
    Ok(Json(json!({
        "code": code,
        "expires_at": rfc3339(command.expires_at),
        "script_url": script_url,
        "windows": format!("irm '{script_url}' | iex"),
        "pwsh": format!("pwsh -c \"irm '{script_url}' | iex\""),
        "download_url": format!("{script_url}?download=1"),
    })))
}

/// `GET /api/settings/microsoft365/setup-commands/current`: where the latest command stands, for
/// administrators: `{state, expires_at, tenant_id}` (`state` is `waiting`, `fetched`, `done` or
/// `expired`; `tenant_id` is set when done), or `{state: null}` when none was made.
pub(crate) async fn current_command(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    let Some(command) = state
        .db()
        .current_setup_command()
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    else {
        return Ok(Json(json!({ "state": null })));
    };
    let word = match command.state(OffsetDateTime::now_utc()) {
        CommandState::Waiting => "waiting",
        CommandState::Fetched => "fetched",
        CommandState::Done => "done",
        CommandState::Expired => "expired",
    };
    Ok(Json(json!({
        "state": word,
        "expires_at": rfc3339(command.expires_at),
        "tenant_id": command.tenant_id,
    })))
}

/// `GET /api/microsoft365/setup-script/{code}`, no sign-in: the script for a live code (which is
/// marked fetched, not used, so a download followed by a run works), the expired script for any
/// other. `?download=1` makes it a file.
pub(crate) async fn script(
    State(state): State<AppState>,
    Path(code): Path<String>,
    Query(query): Query<ScriptQuery>,
) -> Result<Response, ApiError> {
    let download = query.download.as_deref() == Some("1");
    let now = OffsetDateTime::now_utc();
    let db = state.db();
    let live = db
        .live_setup_command(&hash_of(&code), now)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let Some(command) = live else {
        return Ok(script_answer(EXPIRED_SCRIPT.to_owned(), download));
    };
    db.mark_setup_command_fetched(command.id, now)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(script_answer(
        wrapped_script(&command.origin, &code),
        download,
    ))
}

/// A GUID in its usual text form, lowercased; `None` for anything else.
fn guid(text: &str) -> Option<String> {
    (text.len() == 36 && text.is_ascii())
        .then(|| Uuid::parse_str(text).ok())
        .flatten()
        .map(|id| id.hyphenated().to_string())
}

/// `POST /api/microsoft365/setup-script/{code}`, no sign-in: the script's answer, `{client_id,
/// tenant_id, redirect_uri}`. `200 {saved: true}`, `410 setup_command_used` for a code used
/// before, `404 not_found` for one that is unknown, voided or expired, `400` for ids that are not
/// GUIDs or a `redirect_uri` that is not the command's origin and [`CALLBACK_PATH`] (never
/// echoed). The setting is saved, with the redirect added to its `redirect_uris` (D116), and the
/// code used in one transaction, so of two posts racing with one code exactly one saves.
pub(crate) async fn save_client(
    State(state): State<AppState>,
    Path(code): Path<String>,
    JsonBody(ids): JsonBody<ClientIds>,
) -> Result<Json<Value>, ApiError> {
    if !setup_command_allowed(&state) {
        return Err(ApiError::NotFound);
    }
    let (Some(client_id), Some(tenant_id)) = (guid(&ids.client_id), guid(&ids.tenant_id)) else {
        return Err(ApiError::BadRequest);
    };
    let now = OffsetDateTime::now_utc();
    let hash = hash_of(&code);
    // A live command must name its own callback; a used or unknown one is answered as such below.
    let live = state
        .db()
        .live_setup_command(&hash, now)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if let Some(command) = &live
        && ids.redirect_uri != format!("{}{CALLBACK_PATH}", command.origin)
    {
        return Err(ApiError::BadRequest);
    }
    let outcome = state
        .db()
        .use_setup_command(&hash, &client_id, &tenant_id, &ids.redirect_uri, now)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    match outcome {
        UseOutcome::Saved(saved) => {
            record(
                &state,
                NewEvent {
                    kind: "graph_setup_client.saved",
                    actor: None,
                    subject: None,
                    document: None,
                    node: None,
                    detail: json!({
                        "client_id": saved.client_id,
                        "tenant_id": saved.tenant_id,
                        "redirect_uri": ids.redirect_uri,
                    }),
                },
            )
            .await;
            Ok(Json(json!({ "saved": true })))
        }
        UseOutcome::Used => Err(ApiError::SetupCommandUsed),
        UseOutcome::Unknown => Err(ApiError::NotFound),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_cleaned_or_refused() {
        assert_eq!(
            clean_origin("https://Share.Example.com/").as_deref(),
            Some("https://share.example.com")
        );
        assert_eq!(
            clean_origin("http://127.0.0.1:8080").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            clean_origin("http://[::1]:3000").as_deref(),
            Some("http://[::1]:3000")
        );
        for bad in [
            "javascript:x",
            "https://a/b",
            "https://a//",
            "https://a?x",
            "https://a#x",
            "https://u@a",
            "https://a'b",
            "https://a b",
            "https://a:0",
            "https://a:99999",
            "https://a:",
            "https://",
            "ftp://a",
            "",
        ] {
            assert_eq!(clean_origin(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_origins_microsoft_returns_to_are_kept() {
        for good in [
            "https://share.example.com",
            "https://192.168.1.10:8443",
            "http://localhost:8787",
            "http://127.0.0.1",
            "http://LocalHost/",
        ] {
            assert!(returnable_origin(good).is_ok(), "{good}");
        }
        for bad in [
            "http://192.168.1.10:8787",
            "http://share.example.com",
            "http://[::1]:8787",
            "http://localhost.example.com",
            "http://127.0.0.2",
        ] {
            assert_eq!(
                returnable_origin(bad),
                Err(ApiError::OriginNotHttps),
                "{bad}"
            );
        }
        assert_eq!(returnable_origin("ftp://a"), Err(ApiError::BadOrigin));
    }

    #[test]
    fn quotes_are_doubled() {
        assert_eq!(quoted("a'b"), "a''b");
        assert_eq!(
            quoted("\u{2018}\u{2019}\u{201A}\u{201B}x"),
            "\u{2018}\u{2018}\u{2019}\u{2019}\u{201A}\u{201A}\u{201B}\u{201B}x"
        );
    }
}
