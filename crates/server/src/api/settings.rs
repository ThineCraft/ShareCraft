//! The organisation's settings: sharing (whether anyone links may be made and used, and how
//! long one may last), the regional defaults of sites (language and time zone), the file
//! types blocked everywhere, the malware scanner, the approved file shares and the approved
//! S3 endpoints with their default budgets, and the Microsoft 365 tenants with the SharePoint
//! libraries approved for connection.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use collab_core::ids::{NodeId, UserId};
use records::{
    ANYONE_LINK_MAX_DAYS, ANYONE_LINKS, AccessError, DEFAULT_LANGUAGE, DEFAULT_TIME_ZONE,
    DESKTOP_INSTALLER_URL, DESKTOP_SYNC, EndpointRefusal, GraphLibrary, GraphTenant,
    INSTALLER_URL_MAX_CHARS, IpRange, NewEvent, NewGraphLibrary, NewGraphTenant, PathRefusal,
    RegionalDefaults, S3_BYTES_DOWN, S3_ENDPOINTS, S3_LIST_REQUESTS, S3_READ_REQUESTS, S3Endpoint,
    SCANNER_MAX_BYTES, SCANNER_TIMEOUT_SECONDS, SCANNER_TOO_LARGE, SCANNER_UNAVAILABLE,
    SCANNER_URL, SHARE_CACHE_MAX_BYTES, SHARE_LIST_SECONDS, SHARE_ROOTS, SOURCE_MAX_FILES,
    ScannerSettings, SharePath, SharingSettings, usable_here, valid_root, valid_scanner_setting,
    validate_language, validate_time_zone,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use super::{ApiError, JsonBody};
use crate::AppState;
use crate::auth::Signed;
use crate::graph::{
    Graph, GraphBases, GraphError, NO_SECRET, http_client, secret_context, site_of_address,
};
use crate::graph_auth::{AppTokens, is_guid, read_address, sharepoint_tenant};
use crate::icap::Client;
use crate::secrets::Secret;
use crate::share::canonical_share_path;
use crate::share_login::{LoginFailure, Turn, remote_of};
use records::{SecretId, SourceState};

/// The longest the test of new scanner settings waits for the scanner.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest `anyone_link_max_days` may be, as the records layer allows.
const MAX_DAYS_LIMIT: i64 = 365;

pub(super) fn path_reason(reason: PathRefusal) -> &'static str {
    match reason {
        PathRefusal::NotAbsolute | PathRefusal::Empty => "relative",
        PathRefusal::Traversal => "traversal",
        PathRefusal::DevicePrefix => "device",
        PathRefusal::Stream => "stream",
        PathRefusal::TooLong => "too_long",
        PathRefusal::WholeDrive => "whole_drive",
        PathRefusal::AdministrativeShare => "administrative_share",
        PathRefusal::OtherSystem => "other_system",
        PathRefusal::EmptySegment
        | PathRefusal::BadCharacter
        | PathRefusal::DeviceName
        | PathRefusal::TrailingDotOrSpace => "characters",
    }
}

/// Whether `path` and the server's private data folder overlap, lexically or after resolving
/// links. Canonicalization uses the file-system seam and never exposes its error text. Like
/// every other connect lookup it holds one of the server's lookup permits
/// ([`crate::share::SHARE_LOOKUPS`]) for its whole blocking call and is waited for no later
/// than `deadline`.
///
/// # Errors
/// `503 unavailable` when no lookup permit comes free by `deadline` (the server's lookups are
/// already tied up, most likely by a hung share server); `share_unreachable` (`offline`) when
/// the lookup does not finish by `deadline`. A lookup that fails answers no overlap.
pub(super) async fn overlaps_data_folder(
    state: &AppState,
    path: &SharePath,
    deadline: tokio::time::Instant,
) -> Result<bool, ApiError> {
    let data_text = state.config().data_dir.to_string_lossy();
    if let Ok(data) = SharePath::parse(&data_text)
        && (path.is_within(&data) || data.is_within(path))
    {
        return Ok(true);
    }
    let permit = tokio::time::timeout_at(deadline, state.shares().lookups().acquire_owned())
        .await
        .map_err(|_| ApiError::Unavailable)?
        .map_err(|_| ApiError::Unavailable)?;
    let fs = state.shares().fs();
    let share = path.to_path_buf();
    let data = state.config().data_dir.clone();
    let overlap = tokio::time::timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || {
            let overlap = (|| {
                let share = fs.canonical(&share, &share).ok()?;
                let data = fs.canonical(&data, &data).ok()?;
                // Windows canonical paths carry a `\\?\` prefix, which only this conversion
                // removes.
                let share = canonical_share_path(&share).ok()?;
                let data = canonical_share_path(&data).ok()?;
                Some(share.is_within(&data) || data.is_within(&share))
            })();
            drop(permit);
            overlap
        }),
    )
    .await
    .map_err(|_| ApiError::ShareUnreachable("offline"))?;
    Ok(overlap.ok().flatten().unwrap_or(false))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShareSettingsChange {
    roots: Option<Vec<String>>,
    cache_max_bytes: Option<Value>,
    list_seconds: Option<Value>,
    max_files: Option<Value>,
}

async fn shares_out(state: &AppState) -> Result<Value, ApiError> {
    let settings = state
        .db()
        .share_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let cache = state
        .db()
        .cached_bytes()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let runs_as = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok();
    // Never the password: only who the stored login is, and when it was set.
    let logins: Vec<Value> = state
        .db()
        .share_logins()
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .into_iter()
        .map(|login| {
            json!({
                "server": login.server,
                "username": login.username,
                "set_at": super::nodes::rfc3339(Some(login.set_at)),
            })
        })
        .collect();
    Ok(json!({
        "logins": logins,
        "roots": settings.roots.iter().map(SharePath::display).collect::<Vec<_>>(),
        "cache_max_bytes": settings.cache_max_bytes,
        "list_seconds": settings.list_seconds,
        "max_files": settings.max_files,
        "cache": { "bytes": cache },
        "runs_as": runs_as,
    }))
}

/// `GET /api/settings/shares`: approved share roots and listing/cache limits, for administrators.
pub(crate) async fn shares(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Value>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    Ok(Json(shares_out(&state).await?))
}

/// `PUT /api/settings/shares`: changes the supplied file-share settings, for administrators.
pub(crate) async fn change_shares(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(change): JsonBody<ShareSettingsChange>,
) -> Result<Json<Value>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    let roots = match change.roots {
        None => None,
        Some(values) => {
            // Every root's data-folder lookup together waits no longer than one listing may.
            let list_seconds = state
                .db()
                .share_settings()
                .await
                .map_err(|e| ApiError::unavailable(&e))?
                .list_seconds;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(list_seconds);
            let mut parsed = Vec::with_capacity(values.len());
            for value in &values {
                let path = SharePath::parse(value)
                    .map_err(|reason| ApiError::InvalidSharePath(path_reason(reason)))?;
                valid_root(&path)
                    .and_then(|()| usable_here(&path))
                    .map_err(|reason| ApiError::InvalidSharePath(path_reason(reason)))?;
                if overlaps_data_folder(&state, &path, deadline).await? {
                    return Err(ApiError::ShareNotApproved);
                }
                parsed.push(path.display());
            }
            Some(json!(parsed))
        }
    };
    let changes = [
        (SHARE_ROOTS, roots),
        (SHARE_CACHE_MAX_BYTES, change.cache_max_bytes),
        (SHARE_LIST_SECONDS, change.list_seconds),
        (SOURCE_MAX_FILES, change.max_files),
    ];
    if changes.iter().all(|(_, value)| value.is_none()) {
        return Err(ApiError::InvalidRequest);
    }
    // Validate every value before writing the first one, so a bad later field changes nothing.
    for (key, value) in changes
        .iter()
        .filter_map(|(key, value)| value.as_ref().map(|v| (*key, v)))
    {
        let valid = match key {
            SHARE_ROOTS => true,
            SHARE_CACHE_MAX_BYTES => value.as_u64().is_some_and(|n| n >= 256 * 1024 * 1024),
            SHARE_LIST_SECONDS => value.as_u64().is_some_and(|n| (30..=3_600).contains(&n)),
            SOURCE_MAX_FILES => value.as_i64().is_some_and(|n| n >= 1),
            _ => false,
        };
        if !valid {
            return Err(ApiError::InvalidRequest);
        }
    }
    let changes: Vec<(&str, Value)> = changes
        .into_iter()
        .filter_map(|(key, value)| value.map(|v| (key, v)))
        .collect();
    let roots_changed = changes.iter().any(|(key, _)| *key == SHARE_ROOTS);
    let mut roots_turn = if roots_changed {
        Some(
            state
                .db()
                .lock_share_connections(SHARE_TURN_WAIT)
                .await
                .map_err(|e| ApiError::unavailable(&e))?
                .ok_or(ApiError::Unavailable)?,
        )
    } else {
        None
    };
    // A server left with no approved root loses its stored login in the same transaction.
    let orphaned = state
        .db()
        .set_settings_pruning_logins(signed.session.user.id, changes)
        .await?;
    drop(roots_turn.take());
    for secret in orphaned {
        state.secret_store().forget(state.db(), secret).await;
    }
    if roots_changed {
        // A server whose login went with its last root is signed out of.
        match state.db().share_logins().await {
            Ok(logins) => {
                let kept: Vec<String> = logins.into_iter().map(|login| login.server).collect();
                state
                    .share_logins()
                    .forget_servers_except(&state, &kept)
                    .await;
            }
            Err(e) => eprintln!("sharecraft-server: cannot read the stored share logins: {e}"),
        }
    }
    if roots_changed {
        // A share stopped because its folder was not approved is not retried on its own; the
        // roots changed, so each is made due and woken. Nothing about it fails this request.
        match state.db().requeue_stopped_shares().await {
            Ok(libraries) => {
                for library in libraries {
                    state.sources().forget_failures(library);
                    state.sources().wake(library);
                }
            }
            Err(e) => eprintln!("sharecraft-server: cannot wake stopped shares: {e}"),
        }
    }
    Ok(Json(shares_out(&state).await?))
}

/// The body of `PUT /api/settings/shares/logins/{server}`. Not `Debug`: it holds a password.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShareLoginChange {
    username: Option<String>,
    password: Option<String>,
}

/// Whether `text` is a lower-case host name or address: dot-separated labels of one to 63
/// letters, digits, hyphens and underscores, none starting or ending with a hyphen.
fn valid_server(text: &str) -> bool {
    text.len() <= 255
        && text.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

/// User names are 1 to 256 characters with no control characters and no `/`.
fn valid_login_username(text: &str) -> bool {
    (1..=256).contains(&text.chars().count()) && !text.chars().any(|c| c.is_control() || c == '/')
}

/// Passwords are 1 to 256 bytes with no NUL.
fn valid_login_password(text: &str) -> bool {
    (1..=256).contains(&text.len()) && !text.contains('\0')
}

/// Why a login was not stored: an API failure, or the sign-in with it to `server` failed. The
/// answer names the server, never the user name or password.
pub(crate) enum LoginError {
    Api(ApiError),
    /// 422 `login_refused`: the file server refused the user name and password.
    Refused(String),
    /// 409 `login_conflict`: this server already holds a connection to the file server with
    /// other credentials.
    Conflict(String),
    /// 503 `server_unreachable`: the file server could not be reached.
    Unreachable(String),
}

impl From<ApiError> for LoginError {
    fn from(error: ApiError) -> Self {
        LoginError::Api(error)
    }
}

impl axum::response::IntoResponse for LoginError {
    fn into_response(self) -> axum::response::Response {
        use axum::http::StatusCode;
        let (status, code, server, message) = match self {
            LoginError::Api(error) => return error.into_response(),
            LoginError::Refused(server) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "login_refused",
                format!(r"\\{server}"),
                format!(
                    r"The file server \\{server} refused that user name and password, so the login was not stored."
                ),
            ),
            LoginError::Conflict(server) => (
                StatusCode::CONFLICT,
                "login_conflict",
                format!(r"\\{server}"),
                format!(
                    r"This server already holds a connection to \\{server} with other credentials, for example a mapped drive, so the login was not stored. Remove that connection, then try again."
                ),
            ),
            LoginError::Unreachable(server) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "server_unreachable",
                format!(r"\\{server}"),
                format!(
                    r"The file server \\{server} could not be reached, so the login was not stored."
                ),
            ),
        };
        (
            status,
            Json(json!({ "error": code, "server": server, "message": message })),
        )
            .into_response()
    }
}

/// What the stored login of `server` must pass before it is stored: this process signs out of
/// the server, then signs in with the new login to the share of one of its approved roots.
/// Answers that share (`\\host\share`), which stays signed in to. Under the turn of the
/// share logins (no read signs in meanwhile), not under the share-connection turn: signing in
/// waits on the network.
async fn before_storing_login(
    state: &AppState,
    turn: &Turn<'_>,
    server: &str,
    username: &str,
    password: &str,
) -> Result<String, LoginError> {
    let remote = state
        .db()
        .share_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .roots
        .iter()
        .filter(|root| root.server().as_deref() == Some(server))
        .find_map(remote_of)
        .ok_or(ApiError::NoRootOnServer)?;
    let wait = state.shares().operation_timeout();
    state
        .share_logins()
        .sign_out_of_server(turn, server, wait)
        .await;
    let answer = crate::share_login::connect(
        state.share_logins().connector(),
        remote.clone(),
        username.to_owned(),
        Secret::new(password),
        wait,
    )
    .await;
    match answer {
        Ok(()) => Ok(remote),
        Err(LoginFailure::Refused) => Err(LoginError::Refused(server.to_owned())),
        Err(LoginFailure::Conflict) => Err(LoginError::Conflict(server.to_owned())),
        Err(failure) => {
            if let LoginFailure::Other(code) = failure {
                eprintln!("sharecraft-server: signing in to {server} failed with error {code}");
            }
            Err(LoginError::Unreachable(server.to_owned()))
        }
    }
}

/// Makes every connected share on `server` due at once and wakes it: one stopped because its
/// stored login was refused, or waiting to retry, is tried again with the new login.
async fn wake_server(state: &AppState, server: &str) {
    let sources = match state.db().share_sources().await {
        Ok(sources) => sources,
        Err(e) => {
            eprintln!("sharecraft-server: cannot wake the shares of a file server: {e}");
            return;
        }
    };
    for (library, location) in sources {
        let on_server = SharePath::parse(&location)
            .ok()
            .and_then(|path| path.server())
            .is_some_and(|host| host == server);
        if !on_server {
            continue;
        }
        let stopped = matches!(
            state.db().source_of(library).await,
            Ok(Some((_, status)))
                if matches!(status.state, SourceState::NotConnected | SourceState::Failed)
        );
        if stopped && let Err(e) = state.db().requeue_source(library, None).await {
            eprintln!("sharecraft-server: cannot wake a share: {e}");
        }
        state.sources().forget_failures(library);
        state.sources().wake(library);
    }
}

/// `PUT /api/settings/shares/logins/{server}`: stores the one login used for every approved
/// folder on `server`, for administrators.
pub(crate) async fn set_share_login(
    State(state): State<AppState>,
    signed: Signed,
    axum::extract::Path(server): axum::extract::Path<String>,
    JsonBody(change): JsonBody<ShareLoginChange>,
) -> Result<Json<Value>, LoginError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden.into());
    }
    let (Some(username), Some(password)) = (change.username, change.password) else {
        return Err(ApiError::InvalidRequest.into());
    };
    if !valid_server(&server)
        || !valid_login_username(&username)
        || !valid_login_password(&password)
    {
        return Err(ApiError::InvalidRequest.into());
    }
    if !state.share_logins().supported() {
        return Err(ApiError::LoginsWindowsOnly.into());
    }
    if !has_root_on(&state, &server).await? {
        return Err(ApiError::NoRootOnServer.into());
    }
    let logins = state.share_logins();
    // Signing out, signing in with the new login and recording it happen in the logins' turn,
    // so no read signs in with the old login in between (which would make this sign-in
    // conflict). Signed in before anything is stored, and outside the share-connection turn.
    let turn = logins.turn().await;
    let remote = before_storing_login(&state, &turn, &server, &username, &password).await?;
    let stored = store_login(&state, &signed, &server, &username, &password).await;
    let secret = match stored {
        Ok(secret) => secret,
        Err(e) => {
            // The new login was not stored: the connection made with it is not recorded
            // anywhere, so it is undone here or later sign-ins would meet it (error 1219).
            let wait = state.shares().operation_timeout();
            logins.sign_out_of_server(&turn, &server, wait).await;
            crate::share_login::sign_out(logins.connector(), vec![remote], true, wait).await;
            return Err(e.into());
        }
    };
    logins.remember(&turn, &remote, secret);
    drop(turn);
    wake_server(&state, &server).await;
    Ok(Json(shares_out(&state).await?))
}

/// Whether an approved root is on `server`.
async fn has_root_on(state: &AppState, server: &str) -> Result<bool, ApiError> {
    Ok(state
        .db()
        .share_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .roots
        .iter()
        .any(|root| root.server().as_deref() == Some(server)))
}

/// Stores the login of `server`, forgetting the one it replaces, and answers its secret.
async fn store_login(
    state: &AppState,
    signed: &Signed,
    server: &str,
    username: &str,
    password: &str,
) -> Result<SecretId, ApiError> {
    // Under the share-connection turn, so a change of roots cannot slip in between the check
    // that the server has a root and the storing of its login.
    let turn = state
        .db()
        .lock_share_connections(SHARE_TURN_WAIT)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::Unavailable)?;
    if !has_root_on(state, server).await? {
        return Err(ApiError::NoRootOnServer);
    }
    let context = format!("share-login:{server}");
    let secret = state
        .secret_store()
        .put(state.db(), password.as_bytes(), context.as_bytes())
        .await
        .map_err(|e| ApiError::secret(&e))?;
    let replaced = match state
        .db()
        .set_share_login(signed.session.user.id, server, username, secret)
        .await
    {
        Ok(replaced) => replaced,
        Err(e) => {
            state.secret_store().forget(state.db(), secret).await;
            return Err(ApiError::unavailable(&e));
        }
    };
    drop(turn);
    if let Some(old) = replaced {
        state.secret_store().forget(state.db(), old).await;
    }
    Ok(secret)
}

/// `DELETE /api/settings/shares/logins/{server}`: removes the stored login of `server`, for
/// administrators. A server without one is not an error.
pub(crate) async fn remove_share_login(
    State(state): State<AppState>,
    signed: Signed,
    axum::extract::Path(server): axum::extract::Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    if !valid_server(&server) {
        return Err(ApiError::InvalidRequest);
    }
    let turn = state
        .db()
        .lock_share_connections(SHARE_TURN_WAIT)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::Unavailable)?;
    let removed = state
        .db()
        .remove_share_login_as(signed.session.user.id, &server)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    drop(turn);
    state.share_logins().forget_server(&state, &server).await;
    if let Some(secret) = removed {
        state.secret_store().forget(state.db(), secret).await;
    }
    Ok(Json(shares_out(&state).await?))
}

/// The most approved S3 endpoints, as the records layer allows.
const MAX_S3_ENDPOINTS: usize = 20;

/// The word an answer gives for an endpoint refusal.
fn refusal_word(refusal: EndpointRefusal) -> &'static str {
    match refusal {
        EndpointRefusal::Empty => "empty",
        EndpointRefusal::NotHttps => "not_https",
        EndpointRefusal::HasPath => "has_path",
        EndpointRefusal::HasQuery => "has_query",
        EndpointRefusal::HasCredentials => "has_credentials",
        EndpointRefusal::BadHost => "bad_host",
        EndpointRefusal::AddressLiteral => "address_literal",
        EndpointRefusal::BadPort => "bad_port",
        EndpointRefusal::BadRegion => "bad_region",
        EndpointRefusal::BadName => "bad_name",
        EndpointRefusal::NameTaken => "name_taken",
        EndpointRefusal::TooMany => "too_many",
        EndpointRefusal::BadRange => "bad_range",
        EndpointRefusal::Reserved => "reserved",
    }
}

/// Deserialises a field that may be `null`, telling `null` (`Some(Value::Null)`) from absent
/// (`None`, with `#[serde(default)]`).
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// The body of `PUT /api/settings/s3`: the settings to change, at least one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct S3SettingsChange {
    /// `[{name, url, region, path_style, allow}]`: the whole list, replacing the old one.
    endpoints: Option<Value>,
    /// At least 1,000.
    list_requests: Option<Value>,
    /// At least 1,000.
    read_requests: Option<Value>,
    /// At least 1 GiB, or `null` for no limit.
    #[serde(default, deserialize_with = "present")]
    bytes_down: Option<Value>,
}

/// One approved endpoint as it is stored, checked as the records layer checks it (HTTPS only,
/// no path, query or credentials, no address literal outside the entry's own ranges). A
/// default `:443` is taken off the address, so the stored address is the one signed and sent.
fn stored_endpoint(index: usize, value: &Value) -> Result<(String, Value), ApiError> {
    let bad = |reason| ApiError::InvalidS3Endpoint(Some(index), reason);
    let object = value.as_object().ok_or(bad("bad_name"))?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "name" | "url" | "region" | "path_style" | "allow"
        )
    }) {
        return Err(bad("unknown_field"));
    }
    let text = |field: &str, refusal: &'static str| {
        object
            .get(field)
            .and_then(Value::as_str)
            .ok_or(bad(refusal))
    };
    let name = text("name", "bad_name")?;
    let url = text("url", "empty")?;
    let region = text("region", "bad_region")?;
    let path_style = match object.get("path_style") {
        None => false,
        Some(value) => value.as_bool().ok_or(bad("bad_path_style"))?,
    };
    let allow = match object.get("allow") {
        None => Vec::new(),
        Some(value) => value
            .as_array()
            .ok_or(bad("bad_range"))?
            .iter()
            .map(|range| range.as_str().map(str::to_owned).ok_or(bad("bad_range")))
            .collect::<Result<Vec<_>, _>>()?,
    };
    let endpoint = S3Endpoint::parse(name, url, region, path_style, &allow, false)
        .map_err(|refusal| bad(refusal_word(refusal)))?;
    let url = if endpoint.https() && endpoint.port() == Some(443) {
        endpoint
            .url
            .strip_suffix(":443")
            .unwrap_or(&endpoint.url)
            .to_owned()
    } else {
        endpoint.url.clone()
    };
    Ok((
        endpoint.name.clone(),
        json!({
            "name": endpoint.name,
            "url": url,
            "region": endpoint.region,
            "path_style": endpoint.path_style,
            "allow": endpoint.allow.iter().map(IpRange::display).collect::<Vec<_>>(),
        }),
    ))
}

/// The S3 settings as answered: the approved endpoints, the default monthly budgets and how
/// many libraries use each endpoint (by name).
async fn s3_out(state: &AppState) -> Result<Value, ApiError> {
    let settings = state
        .db()
        .s3_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let in_use = state
        .db()
        .s3_endpoints_in_use()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(json!({
        "endpoints": settings
            .endpoints
            .iter()
            .map(|endpoint| json!({
                "name": endpoint.name,
                "url": endpoint.url,
                "region": endpoint.region,
                "path_style": endpoint.path_style,
                "allow": endpoint.allow.iter().map(IpRange::display).collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>(),
        "list_requests": settings.list_requests,
        "read_requests": settings.read_requests,
        "bytes_down": settings.bytes_down,
        "in_use": in_use
            .into_iter()
            .map(|(name, libraries)| (name, json!(libraries)))
            .collect::<serde_json::Map<String, Value>>(),
    }))
}

/// `GET /api/settings/s3`: the approved S3 endpoints, the default monthly budgets and
/// `in_use` (`{name: libraries}`), for administrators (`403` otherwise).
pub(crate) async fn s3(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Value>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    Ok(Json(s3_out(&state).await?))
}

/// `GET /api/s3/endpoints`: the names of the approved S3 endpoints as `[{name}]`, and nothing
/// else (no address, region, addressing style or ranges), for anyone signed in (`401` otherwise).
pub(crate) async fn s3_names(
    State(state): State<AppState>,
    _signed: Signed,
) -> Result<Json<Value>, ApiError> {
    let settings = state
        .db()
        .s3_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(Value::Array(
        settings
            .endpoints
            .iter()
            .map(|endpoint| json!({ "name": endpoint.name }))
            .collect(),
    )))
}

/// `PUT /api/settings/s3 {endpoints?, list_requests?, read_requests?, bytes_down?}`: changes
/// the settings given, for administrators (`403` otherwise). Everything is checked before
/// anything is written, then all of it is written in one transaction or none of it; each
/// changed key is recorded as `setting.changed`, the endpoints without their addresses. `422
/// invalid_s3_endpoint {entry, reason}` names the first bad endpoint; `422 invalid_request`
/// for a budget it does not take, or nothing given. Removing an endpoint disconnects no
/// library: theirs stop reading and listing at once. Answers the settings as they then are.
pub(crate) async fn change_s3(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(change): JsonBody<S3SettingsChange>,
) -> Result<Json<Value>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    let endpoints = match change.endpoints {
        None => None,
        Some(value) => {
            let entries = value
                .as_array()
                .ok_or(ApiError::InvalidS3Endpoint(None, "bad_name"))?;
            if entries.len() > MAX_S3_ENDPOINTS {
                return Err(ApiError::InvalidS3Endpoint(None, "too_many"));
            }
            let mut names: Vec<String> = Vec::with_capacity(entries.len());
            let mut stored = Vec::with_capacity(entries.len());
            for (index, entry) in entries.iter().enumerate() {
                let (name, value) = stored_endpoint(index, entry)?;
                if names.contains(&name) {
                    return Err(ApiError::InvalidS3Endpoint(Some(index), "name_taken"));
                }
                names.push(name);
                stored.push(value);
            }
            Some(Value::Array(stored))
        }
    };
    let changes = [
        (S3_ENDPOINTS, endpoints),
        (S3_LIST_REQUESTS, change.list_requests),
        (S3_READ_REQUESTS, change.read_requests),
        (S3_BYTES_DOWN, change.bytes_down),
    ];
    if changes.iter().all(|(_, value)| value.is_none()) {
        return Err(ApiError::InvalidRequest);
    }
    // Every budget is checked here as the records layer checks it, before anything is written.
    for (key, value) in changes
        .iter()
        .filter_map(|(key, value)| value.as_ref().map(|v| (*key, v)))
    {
        let valid = match key {
            S3_ENDPOINTS => true,
            S3_LIST_REQUESTS | S3_READ_REQUESTS => value
                .as_u64()
                .is_some_and(|n| n >= 1_000 && i64::try_from(n).is_ok()),
            S3_BYTES_DOWN => {
                value.is_null()
                    || value
                        .as_u64()
                        .is_some_and(|n| n >= 1024 * 1024 * 1024 && i64::try_from(n).is_ok())
            }
            _ => false,
        };
        if !valid {
            return Err(ApiError::InvalidRequest);
        }
    }
    let changes: Vec<(&str, Value)> = changes
        .into_iter()
        .filter_map(|(key, value)| value.map(|v| (key, v)))
        .collect();
    state
        .db()
        .set_settings(signed.session.user.id, changes)
        .await?;
    Ok(Json(s3_out(&state).await?))
}

/// The longest a request waits for the organisation-wide share-connection turn before it is
/// refused with a retryable `503 unavailable`. Holders never do file-system I/O under the turn.
pub(crate) const SHARE_TURN_WAIT: Duration = Duration::from_secs(10);

/// `GET /api/settings/sharing`.
#[derive(Serialize)]
pub(crate) struct SharingOut {
    anyone_links: bool,
    anyone_link_max_days: i64,
    /// Whether DriveCraft may sync libraries to computers; on until switched off.
    desktop_sync: bool,
    /// Where the DriveCraft installer is downloaded from; `""` for the default.
    desktop_installer_url: String,
}

impl SharingOut {
    fn new(settings: SharingSettings, desktop_sync: bool, desktop_installer_url: String) -> Self {
        SharingOut {
            anyone_links: settings.anyone_links,
            anyone_link_max_days: settings.anyone_link_max_days,
            desktop_sync,
            desktop_installer_url,
        }
    }
}

/// Where "Install DriveCraft" points when the administrator has not said otherwise.
const DEFAULT_INSTALLER_URL: &str = "https://github.com/ThineCraft/DriveCraft/releases/latest";

/// The stored installer address; `""` when none is set.
async fn stored_installer_url(state: &AppState) -> Result<String, ApiError> {
    let value = state
        .db()
        .setting(DESKTOP_INSTALLER_URL)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(value
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default())
}

/// Whether `text` may be stored as the installer address: empty (the default), or an `https://`
/// address of at most 500 characters that a URL parser reads as one with a host and no user
/// name or password. It is later put into a link by page script, so besides the parse it allows
/// printable ASCII only, without the characters that end an attribute or a tag.
fn valid_installer_url(text: &str) -> bool {
    if text.is_empty() {
        return true;
    }
    if text.chars().count() > INSTALLER_URL_MAX_CHARS || !text.starts_with("https://") {
        return false;
    }
    let plain = |c: char| {
        c.is_ascii_graphic()
            && !matches!(
                c,
                '"' | '\'' | '<' | '>' | '\\' | '`' | '^' | '{' | '}' | '|'
            )
    };
    if !text.chars().all(plain) {
        return false;
    }
    reqwest::Url::parse(text).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some_and(|host| !host.is_empty())
            && url.username().is_empty()
            && url.password().is_none()
    })
}

/// `GET /api/desktop`.
#[derive(Serialize)]
pub(crate) struct DesktopOut {
    enabled: bool,
    installer_url: String,
}

/// `GET /api/desktop`: whether pages offer "Open in desktop" (desktop sync is on) and where
/// "Install DriveCraft" points (the administrator's address, else the ThineCraft release); for
/// anyone signed in.
pub(crate) async fn desktop(
    State(state): State<AppState>,
    _signed: Signed,
) -> Result<Json<DesktopOut>, ApiError> {
    let enabled = crate::sync::sync_enabled(state.db()).await?;
    let mut installer_url = stored_installer_url(&state).await?;
    // A stored value the page could not safely use (written before the server's stricter check,
    // or by another path) is the same as none.
    if installer_url.is_empty() || !valid_installer_url(&installer_url) {
        DEFAULT_INSTALLER_URL.clone_into(&mut installer_url);
    }
    Ok(Json(DesktopOut {
        enabled,
        installer_url,
    }))
}

/// `GET /api/settings/sharing`: the sharing settings, for anyone who manages access somewhere
/// (so that they know what links they may make) and administrators; `403` for anyone else.
pub(crate) async fn show(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<SharingOut>, ApiError> {
    let db = state.db();
    let manages = signed.session.user.is_admin
        || db
            .manages_access_anywhere(signed.session.user.id)
            .await
            .map_err(|e| ApiError::unavailable(&e))?;
    if !manages {
        return Err(ApiError::Forbidden);
    }
    sharing_out(&state).await.map(Json)
}

/// The sharing settings and the desktop sync switch, as answered.
async fn sharing_out(state: &AppState) -> Result<SharingOut, ApiError> {
    let settings = state
        .db()
        .sharing_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let desktop_sync = crate::sync::sync_enabled(state.db()).await?;
    let installer_url = stored_installer_url(state).await?;
    Ok(SharingOut::new(settings, desktop_sync, installer_url))
}

/// The body of `PUT /api/settings/sharing`: the settings to change, at least one.
#[derive(Deserialize)]
pub(crate) struct SharingChange {
    /// A boolean.
    anyone_links: Option<Value>,
    /// An integer from 1 to 365.
    anyone_link_max_days: Option<Value>,
    /// A boolean: whether DriveCraft may sync libraries to computers.
    desktop_sync: Option<Value>,
    /// A string: an `https://` address, or `""` for the default.
    desktop_installer_url: Option<Value>,
}

/// `PUT /api/settings/sharing {anyone_links?, anyone_link_max_days?, desktop_sync?,
/// desktop_installer_url?}` (an `https://` address or `""`): changes
/// the settings given, for administrators (`403` otherwise); `422 invalid_request` for a value
/// of the wrong type or out of range (`desktop_sync` only as a JSON boolean), or none given.
/// Answers the settings as they then are. Switching anyone links off stops every anyone link at
/// once; switching `desktop_sync` off stops every computer's sync at once and signs none out.
pub(crate) async fn change(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(change): JsonBody<SharingChange>,
) -> Result<Json<SharingOut>, ApiError> {
    // A cheap early refusal; the records layer decides again.
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    let changes: Vec<(&str, Value)> = [
        (ANYONE_LINKS, change.anyone_links),
        (ANYONE_LINK_MAX_DAYS, change.anyone_link_max_days),
        (DESKTOP_SYNC, change.desktop_sync),
        (DESKTOP_INSTALLER_URL, change.desktop_installer_url),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key, value)))
    .collect();
    // Checked here as well as by the records layer, so that a bad second value never leaves
    // the first one changed.
    let acceptable = |key: &str, value: &Value| match key {
        ANYONE_LINKS | DESKTOP_SYNC => value.is_boolean(),
        DESKTOP_INSTALLER_URL => value.as_str().is_some_and(valid_installer_url),
        _ => value
            .as_i64()
            .is_some_and(|days| (1..=MAX_DAYS_LIMIT).contains(&days)),
    };
    if changes.is_empty() || !changes.iter().all(|(key, value)| acceptable(key, value)) {
        return Err(ApiError::InvalidRequest);
    }
    let db = state.db();
    let actor = signed.session.user.id;
    for (key, value) in changes {
        db.set_setting(actor, key, value).await?;
    }
    sharing_out(&state).await.map(Json)
}

/// `GET /api/settings/regional`.
#[derive(Serialize)]
pub(crate) struct RegionalOut {
    default_language: String,
    default_time_zone: String,
}

impl From<RegionalDefaults> for RegionalOut {
    fn from(defaults: RegionalDefaults) -> Self {
        RegionalOut {
            default_language: defaults.language,
            default_time_zone: defaults.time_zone,
        }
    }
}

/// `GET /api/settings/regional`: the organisation's default language and time zone, used by
/// pages outside a site and by new sites; for anyone signed in.
pub(crate) async fn regional(
    State(state): State<AppState>,
    _signed: Signed,
) -> Result<Json<RegionalOut>, ApiError> {
    let defaults = state
        .db()
        .regional_defaults()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(defaults.into()))
}

/// The body of `PUT /api/settings/regional`: the defaults to change, at least one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegionalChange {
    default_language: Option<String>,
    default_time_zone: Option<String>,
}

/// `PUT /api/settings/regional {default_language?, default_time_zone?}`: changes the defaults
/// given, for administrators (`403` otherwise); `422 invalid_language` or `invalid_time_zone`
/// for a value that is not one, `invalid_request` for none given. Answers the defaults as they
/// then are. Sites with a record keep their own settings; sites with none follow the new
/// defaults at once.
pub(crate) async fn change_regional(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(change): JsonBody<RegionalChange>,
) -> Result<Json<RegionalOut>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    // Both are checked before either is set, so a bad second value never leaves the first
    // one changed.
    if let Some(tag) = &change.default_language {
        validate_language(tag)?;
    }
    if let Some(zone) = &change.default_time_zone {
        validate_time_zone(zone)?;
    }
    let changes: Vec<(&str, String)> = [
        (DEFAULT_LANGUAGE, change.default_language),
        (DEFAULT_TIME_ZONE, change.default_time_zone),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key, value)))
    .collect();
    if changes.is_empty() {
        return Err(ApiError::InvalidRequest);
    }
    let db = state.db();
    let actor = signed.session.user.id;
    // Under the tree lock, so that no site record is written while the sites with none are
    // brought to the new defaults (they read as the organisation's current defaults).
    let _turn = state.tree_lock().lock().await;
    for (key, value) in changes {
        db.set_setting(actor, key, Value::String(value)).await?;
    }
    if !crate::sites::follow_defaults(&state).await {
        state.tree_out_of_step().store(true, Ordering::SeqCst);
    }
    let defaults = db
        .regional_defaults()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(defaults.into()))
}

/// `GET /api/settings/files`.
#[derive(Serialize)]
pub(crate) struct FilesOut {
    blocked_file_types: Vec<String>,
}

/// `GET /api/settings/files`: the organisation's block list of file types, for administrators
/// (`403` otherwise).
pub(crate) async fn files(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<FilesOut>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    let policy = state
        .db()
        .org_policy()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(FilesOut {
        blocked_file_types: policy.blocked_file_types,
    }))
}

/// The body of `PUT /api/settings/files`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FilesChange {
    /// Extensions, such as `.exe`; trimmed and lower-cased.
    blocked_file_types: Value,
}

/// `PUT /api/settings/files {blocked_file_types}`: sets the organisation's block list, for
/// administrators (`403` otherwise): at most 100 extensions (each trimmed and lower-cased, then
/// 2 to 20 characters of letters, digits and dots with its leading dot), none twice;
/// `422 invalid_request` otherwise. Recorded as `setting.changed`. Answers the list as it then
/// is. It applies at once to every new name, upload, copy and move; files already stored stay,
/// and are marked in their listings. Set under the tree's turn, so a change of the tree never
/// sees the list half way.
pub(crate) async fn change_files(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(change): JsonBody<FilesChange>,
) -> Result<Json<FilesOut>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    let _turn = state.tree_lock().lock().await;
    let blocked_file_types = state
        .db()
        .set_blocked_file_types(signed.session.user.id, &change.blocked_file_types)
        .await?;
    Ok(Json(FilesOut { blocked_file_types }))
}

/// `GET /api/settings/scanner`.
#[derive(Serialize)]
pub(crate) struct ScannerOut {
    scanner_url: String,
    scanner_timeout_seconds: u64,
    scanner_max_bytes: u64,
    scanner_unavailable: &'static str,
    scanner_too_large: &'static str,
}

impl From<ScannerSettings> for ScannerOut {
    fn from(settings: ScannerSettings) -> Self {
        let choice = |allow: bool| if allow { "allow" } else { "hold" };
        ScannerOut {
            scanner_url: settings.url_text,
            scanner_timeout_seconds: settings.timeout_seconds,
            scanner_max_bytes: settings.max_bytes,
            scanner_unavailable: choice(settings.unavailable_allow),
            scanner_too_large: choice(settings.too_large_allow),
        }
    }
}

/// `GET /api/settings/scanner`: the malware scanner settings, for administrators (`403`
/// otherwise).
pub(crate) async fn scanner(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<ScannerOut>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    let settings = state
        .db()
        .scanner_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(settings.into()))
}

/// The body of `PUT /api/settings/scanner`: the settings to change, at least one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScannerChange {
    /// `icap://host[:port]/service`, or empty for no scanner.
    scanner_url: Option<Value>,
    /// 5 to 3600.
    scanner_timeout_seconds: Option<Value>,
    /// At least 1.
    scanner_max_bytes: Option<Value>,
    /// `hold` or `allow`.
    scanner_unavailable: Option<Value>,
    /// `hold` or `allow`.
    scanner_too_large: Option<Value>,
}

/// `PUT /api/settings/scanner {scanner_url?, scanner_timeout_seconds?, scanner_max_bytes?,
/// scanner_unavailable?, scanner_too_large?}`: changes the settings given, for administrators
/// (`403` otherwise), each recorded as `setting.changed`; `422 invalid_scanner_url` for an
/// address that is not `icap://host[:port]/service` (no user name or password), `422
/// invalid_request` for any other value it does not take, or none given; nothing is changed
/// then. The scanner is then asked for its `OPTIONS`: the answer is `{ok: true, server}` when
/// it answers (`server: null` with no scanner), `{ok: false, error}` when it does not. The
/// settings are kept either way, so new files wait until the scanner can be reached. Both carry
/// `settings`, as they then are.
pub(crate) async fn change_scanner(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(change): JsonBody<ScannerChange>,
) -> Result<Json<Value>, ApiError> {
    if !signed.session.user.is_admin {
        return Err(ApiError::Forbidden);
    }
    let changes: Vec<(&str, Value)> = [
        (SCANNER_URL, change.scanner_url),
        (SCANNER_TIMEOUT_SECONDS, change.scanner_timeout_seconds),
        (SCANNER_MAX_BYTES, change.scanner_max_bytes),
        (SCANNER_UNAVAILABLE, change.scanner_unavailable),
        (SCANNER_TOO_LARGE, change.scanner_too_large),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key, value)))
    .collect();
    if changes.is_empty() {
        return Err(ApiError::InvalidRequest);
    }
    // All checked first, so that a bad value never leaves another one changed.
    for (key, value) in &changes {
        if !valid_scanner_setting(key, value) {
            return Err(if *key == SCANNER_URL {
                ApiError::InvalidScannerUrl
            } else {
                ApiError::InvalidRequest
            });
        }
    }
    let db = state.db();
    let actor = signed.session.user.id;
    for (key, value) in changes {
        db.set_setting(actor, key, value).await?;
    }
    state.scanner().wake();
    let settings = db
        .scanner_settings()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let mut answer = match &settings.url {
        None => json!({ "ok": true, "server": null }),
        Some(url) => {
            let timeout = Duration::from_secs(settings.timeout_seconds).min(TEST_TIMEOUT);
            match Client::new(url.clone(), timeout).options().await {
                Ok(options) => json!({ "ok": true, "server": options.server.or(options.istag) }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }
        }
    };
    if let Some(object) = answer.as_object_mut() {
        object.insert(
            "settings".to_owned(),
            serde_json::to_value(ScannerOut::from(settings)).unwrap_or(Value::Null),
        );
    }
    Ok(Json(answer))
}

// ---- Microsoft 365: tenants and approved SharePoint libraries --------------------------------------

/// A client secret this close to its end (or past it) is shown with a warning.
const SECRET_WARNING_DAYS: i64 = 30;
/// The longest a tenant's name may be.
pub(super) const MAX_TENANT_NAME: usize = 80;
/// The longest a client secret may be.
const MAX_CLIENT_SECRET: usize = 512;

const SIGN_IN_REFUSED: &str = "Microsoft 365 did not accept the app's sign-in. \
     Check the application (client) id and the client secret.";
const SECRET_UNREADABLE: &str =
    "The saved client secret could not be read. Type the client secret again.";
const NOT_GRANTED: &str = "ShareCraft has not been given access to this SharePoint site. \
     Ask a SharePoint administrator to grant the app read access to the site, then try again.";
const ADDRESS_CHANGED: &str = "This connection has approved libraries. \
     Withdraw them before you change its SharePoint address.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TenantChange {
    name: String,
    address: String,
    client_id: String,
    client_secret: Option<String>,
    secret_expires: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LibraryApproval {
    tenant: Uuid,
    address: String,
}

pub(super) fn admin_only(signed: &Signed) -> Result<(), ApiError> {
    if signed.session.user.is_admin {
        Ok(())
    } else {
        Err(ApiError::Forbidden)
    }
}

/// Why a sign-in or a tenant lookup failed, as the answer to the person.
pub(super) fn sign_in_failed(error: GraphError) -> ApiError {
    match error {
        GraphError::Unauthorized | GraphError::Forbidden => {
            ApiError::TenantSignInFailed(SIGN_IN_REFUSED.to_owned())
        }
        GraphError::Failed(sentence) => ApiError::TenantSignInFailed(sentence.to_owned()),
        GraphError::Offline | GraphError::Throttled { .. } => ApiError::Microsoft365Unreachable,
        _ => ApiError::TenantSignInFailed(SIGN_IN_REFUSED.to_owned()),
    }
}

/// The Graph and sign-in addresses: the loopback test ones, or Microsoft's.
pub(super) fn graph_bases(state: &AppState) -> Result<GraphBases, ApiError> {
    match &state.config().graph_test_bases {
        Some(bases) => Ok(bases.clone()),
        None => GraphBases::production().map_err(|_| ApiError::Unavailable),
    }
}

/// An event of a change to the Microsoft 365 settings, with the person who made it.
pub(super) fn tenant_event(kind: &'static str, actor: UserId, detail: Value) -> NewEvent {
    NewEvent {
        kind,
        actor: Some(actor),
        subject: None,
        document: None,
        node: None,
        detail,
    }
}

/// Records a change as an event. The change is made already: a failure here is logged and does
/// not undo it. Never given a value that is a secret.
pub(super) async fn record(state: &AppState, event: NewEvent) {
    if let Err(e) = state.db().append_event(&event).await {
        eprintln!("sharecraft-server: a Microsoft 365 settings event could not be written: {e}");
    }
}

fn iso(date: Date) -> String {
    date.to_string()
}

fn rfc3339(at: OffsetDateTime) -> Option<String> {
    at.format(&time::format_description::well_known::Rfc3339)
        .ok()
}

/// How a tenant's client secret stands today, and the sentence to show when it needs a look.
///
/// With `signin` (the administrator can sign in to Microsoft from here), the warning offers
/// "Renew secret" first.
pub(super) fn secret_standing(
    expires: Option<Date>,
    today: Date,
    signin: bool,
) -> (&'static str, Option<String>) {
    let Some(date) = expires else {
        return ("unknown", None);
    };
    if date < today {
        return (
            "expired",
            Some(format!(
                "The client secret ran out on {}. Make a new one in Microsoft Entra and set it here.",
                iso(date)
            )),
        );
    }
    if (date - today).whole_days() <= SECRET_WARNING_DAYS {
        let advice = if signin {
            "Choose Renew secret, or make a new one in Microsoft Entra and set it here."
        } else {
            "Make a new one in Microsoft Entra and set it here before then."
        };
        return (
            "expires_soon",
            Some(format!(
                "The client secret stops working on {}. {advice}",
                iso(date)
            )),
        );
    }
    ("ok", None)
}

fn tenant_out(tenant: &GraphTenant, libraries_using: usize, today: Date, signin: bool) -> Value {
    // Renew secret is only for a connection ShareCraft set up; the page offers it for no other.
    let renewable = signin && tenant.set_up_by == records::SetUpBy::Signin;
    let (status, warning) = secret_standing(tenant.secret_expires, today, renewable);
    json!({
        "set_up_by": tenant.set_up_by.as_str(),
        "check_pending": tenant.check_pending,
        "id": tenant.id,
        "name": tenant.name,
        "host": tenant.host,
        "tenant_id": tenant.tenant_id,
        "client_id": tenant.client_id,
        "secret_set": true,
        "secret_expires": tenant.secret_expires.map(iso),
        "secret_status": status,
        "secret_warning": warning,
        "libraries_using": libraries_using,
    })
}

fn library_out(
    library: &GraphLibrary,
    tenant_name: Option<&str>,
    connected: &[(Uuid, NodeId, String)],
) -> Value {
    let connected: Vec<Value> = connected
        .iter()
        .filter(|(approval, _, _)| *approval == library.id)
        .map(|(_, id, name)| json!({ "id": id, "name": name }))
        .collect();
    json!({
        "id": library.id,
        "name": library.name,
        "site_id": library.site_id,
        "address": library.web_url,
        "tenant": library.tenant,
        "tenant_name": tenant_name,
        "approved_at": rfc3339(library.approved_at),
        "connected": connected,
    })
}

/// The tenants and approved libraries as answered. Never a secret.
async fn microsoft365_out(state: &AppState) -> Result<Value, ApiError> {
    let db = state.db();
    let tenants = db
        .graph_tenants()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let libraries = db
        .graph_libraries()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let connected = db
        .graph_connections()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let today = OffsetDateTime::now_utc().date();
    let signin = super::graph_signin::signin_summary(state).await?;
    let available = signin
        .get("signin_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut answer = json!({
        "tenants": tenants
            .iter()
            .map(|t| {
                let using = libraries.iter().filter(|l| l.tenant == t.id).count();
                tenant_out(t, using, today, available)
            })
            .collect::<Vec<_>>(),
        "libraries": libraries
            .iter()
            .map(|l| {
                let name = tenants.iter().find(|t| t.id == l.tenant).map(|t| t.name.as_str());
                library_out(l, name, &connected)
            })
            .collect::<Vec<_>>(),
    });
    if let (Some(answer), Some(signin)) = (answer.as_object_mut(), signin.as_object()) {
        for (key, value) in signin {
            answer.insert(key.clone(), value.clone());
        }
    }
    Ok(answer)
}

/// `GET /api/settings/microsoft365`: the Microsoft 365 tenants (name, SharePoint host, directory
/// id, app id, whether a client secret is set, when it ends, how many approved libraries use it)
/// and the approved libraries (name, site, address, tenant, the ShareCraft libraries connected
/// through each), for administrators. Never a secret.
pub(crate) async fn microsoft365(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    Ok(Json(microsoft365_out(&state).await?))
}

pub(super) fn parse_expiry(text: Option<&str>) -> Result<Option<Date>, ApiError> {
    match text.map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) => Date::parse(text, &time::format_description::well_known::Iso8601::DATE)
            .map(Some)
            .map_err(|_| ApiError::InvalidRequest),
    }
}

/// `PUT /api/settings/microsoft365/tenants/{id} {name, address, client_id, client_secret?,
/// secret_expires?}`: records the tenant `id`, or changes it, for administrators (`403`
/// otherwise). The directory id is found from the address and the app is signed in with the
/// secret first; only then is anything kept. A failed sign-in changes nothing and answers `422
/// tenant_sign_in_failed`. The secret is kept by the secret store (`503
/// secret_store_unavailable` when it cannot be reached); without a new one, the tenant keeps its
/// secret. A replaced secret is forgotten once the new row has committed. Recorded as
/// `graph_tenant.saved`, with the name and no value.
pub(crate) async fn put_tenant(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
    JsonBody(change): JsonBody<TenantChange>,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    let name = change.name.trim().to_owned();
    if name.is_empty()
        || name.chars().count() > MAX_TENANT_NAME
        || name.chars().any(char::is_control)
    {
        return Err(ApiError::InvalidName);
    }
    let client_id = change.client_id.trim().to_ascii_lowercase();
    if !is_guid(&client_id) {
        return Err(ApiError::InvalidRequest);
    }
    let expires = parse_expiry(change.secret_expires.as_deref())?;
    let new_secret = match change.client_secret.as_deref() {
        None => None,
        Some(secret) if secret.is_empty() || secret.len() > MAX_CLIENT_SECRET => {
            return Err(ApiError::InvalidRequest);
        }
        Some(secret) => Some(secret.to_owned()),
    };
    let host = read_address(&change.address).map_err(sign_in_failed)?;
    let db = state.db();
    let existing = db
        .graph_tenant(id)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;

    // The secret to sign in with: the new one, or the one the tenant keeps.
    let secret = match (&new_secret, &existing) {
        (Some(secret), _) => secret.clone(),
        (None, Some(existing)) => state
            .secret_store()
            .get(db, existing.secret, &secret_context(id))
            .await
            .map_err(|e| ApiError::secret(&e))?
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or_else(|| ApiError::TenantSignInFailed(SECRET_UNREADABLE.to_owned()))?,
        (None, None) => return Err(ApiError::InvalidRequest),
    };

    let bases = graph_bases(&state)?;
    let client = http_client().map_err(|_| ApiError::Unavailable)?;
    let tenant_id = sharepoint_tenant(&client, &bases, &host)
        .await
        .map_err(sign_in_failed)?;
    AppTokens::new(&bases, &tenant_id, &client_id, Secret::new(secret))
        .token(&client, true)
        .await
        .map_err(sign_in_failed)?;

    // Another address under approved libraries would leave them on the wrong tenant.
    if let Some(existing) = &existing
        && (existing.host != host || existing.tenant_id != tenant_id)
    {
        let libraries = db
            .graph_libraries()
            .await
            .map_err(|e| ApiError::unavailable(&e))?;
        if libraries.iter().any(|l| l.tenant == id) {
            return Err(ApiError::TenantSignInFailed(ADDRESS_CHANGED.to_owned()));
        }
    }

    // Signed in: now the secret is kept, and the row that names it.
    let stored = match &new_secret {
        Some(secret) => Some(
            state
                .secret_store()
                .put(db, secret.as_bytes(), &secret_context(id))
                .await
                .map_err(|e| ApiError::secret(&e))?,
        ),
        None => None,
    };
    let Some(secret_id) = stored.or(existing.as_ref().map(|t| t.secret)) else {
        return Err(ApiError::InvalidRequest);
    };
    let recorded = db
        .put_graph_tenant(&NewGraphTenant {
            id,
            name: name.clone(),
            host: host.clone(),
            tenant_id,
            client_id,
            secret: secret_id,
            secret_expires: expires,
            set_by: signed.session.user.id,
            setup: None,
            check_pending: false,
        })
        .await;
    let replaced = match recorded {
        Ok(replaced) => replaced,
        Err(e) => {
            // The row did not commit: the secret just kept is not wanted.
            if let Some(stored) = stored {
                state.secret_store().forget(db, stored).await;
            }
            return Err(match e {
                AccessError::Exists => ApiError::TenantExists,
                other => other.into(),
            });
        }
    };
    if let Some(old) = replaced {
        state.secret_store().forget(db, old).await;
    }
    state.graphs().forget(id);
    record(
        &state,
        tenant_event(
            "graph_tenant.saved",
            signed.session.user.id,
            json!({ "tenant": name, "host": host }),
        ),
    )
    .await;
    let saved = db
        .graph_tenant(id)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::Unavailable)?;
    let using = db
        .graph_libraries()
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .iter()
        .filter(|l| l.tenant == id)
        .count();
    Ok(Json(tenant_out(
        &saved,
        using,
        OffsetDateTime::now_utc().date(),
        super::graph_signin::setup_client(&state).await?.is_some(),
    )))
}

/// `DELETE /api/settings/microsoft365/tenants/{id}`: removes the tenant and forgets its secret,
/// for administrators; `409 tenant_in_use` while an approved library uses it, `404` when there
/// is no such tenant. Recorded as `graph_tenant.removed`.
pub(crate) async fn remove_tenant(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    let db = state.db();
    let name = db
        .graph_tenant(id)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .map(|t| t.name);
    let secret = db.remove_graph_tenant(id).await.map_err(|e| match e {
        AccessError::InUse => ApiError::TenantInUse,
        other => other.into(),
    })?;
    state.secret_store().forget(db, secret).await;
    state.graphs().forget(id);
    record(
        &state,
        tenant_event(
            "graph_tenant.removed",
            signed.session.user.id,
            json!({ "tenant": name }),
        ),
    )
    .await;
    Ok(Json(json!({ "removed": true })))
}

/// The client of the tenant `tenant`, or why it cannot be had.
async fn graph_of(state: &AppState, tenant: Uuid) -> Result<Arc<Graph>, ApiError> {
    state
        .graphs()
        .for_tenant(state, tenant)
        .await
        .map_err(|e| match e {
            GraphError::NotFound => ApiError::NotFound,
            GraphError::Failed(NO_SECRET) => ApiError::SecretStoreUnavailable,
            _ => ApiError::Unavailable,
        })
}

/// `422 library_not_granted`: the app is not allowed to read the site. The site and the app's
/// client id are what the SharePoint administrator needs to grant it.
fn not_granted(site_id: &str, client_id: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
            "error": "library_not_granted",
            "site_id": site_id,
            "client_id": client_id,
            "message": NOT_GRANTED,
        })),
    )
        .into_response()
}

/// What a library lookup that failed means to the person.
fn library_failed(error: GraphError) -> ApiError {
    match error {
        GraphError::Unauthorized => ApiError::TenantSignInFailed(SIGN_IN_REFUSED.to_owned()),
        GraphError::Failed(sentence) => ApiError::LibraryNotFound(sentence),
        GraphError::NotFound => ApiError::LibraryNotFound(LIBRARY_NOT_FOUND),
        GraphError::Offline | GraphError::Throttled { .. } => ApiError::Microsoft365Unreachable,
        _ => ApiError::Unavailable,
    }
}

const LIBRARY_NOT_FOUND: &str = "SharePoint could not find that library.";

/// `POST /api/settings/microsoft365/libraries {tenant, address}`: approves the SharePoint
/// library at `address` for connection, for administrators. The address is resolved and the
/// library's top folder read, to prove the app can see it. When SharePoint refuses, `422
/// library_not_granted` names the site and the app's client id, for the grant request.
/// Recorded as `graph_library.approved`.
pub(crate) async fn approve_library(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(approval): JsonBody<LibraryApproval>,
) -> Result<Response, ApiError> {
    admin_only(&signed)?;
    let tenant = state
        .db()
        .graph_tenant(approval.tenant)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    match approve_as_app(&state, &tenant, &approval.address, signed.session.user.id).await? {
        Approved::Library(library) => Ok(Json(library).into_response()),
        Approved::NotGranted { site_id } => Ok(not_granted(&site_id, &tenant.client_id)),
    }
}

/// What approving a library as ShareCraft's own app found.
pub(crate) enum Approved {
    /// Approved: the library as the route answers it.
    Library(Value),
    /// SharePoint refused the app: the site the grant is for.
    NotGranted { site_id: String },
}

/// Approves the library at `address` as the tenant's own app: resolves it, reads its top
/// folder to prove the app can see it, and records the approval by `by`. Recorded as
/// `graph_library.approved`. A connection that was waiting for Microsoft to accept its secret
/// is no longer, once this has worked.
pub(crate) async fn approve_as_app(
    state: &AppState,
    tenant: &GraphTenant,
    address: &str,
    by: UserId,
) -> Result<Approved, ApiError> {
    let db = state.db();
    let graph = graph_of(state, tenant.id).await?;
    // A refused sign-in may be another front end's renewal of the secret (design D98): the
    // connection is read again and the request repeated once with a rebuilt client.
    let (graph, (drive, site_id)) = match state
        .graphs()
        .with_rebuild(state, tenant.id, graph, |graph| async move {
            graph.resolve_library(address).await
        })
        .await
    {
        Ok(found) => found,
        Err(GraphError::Forbidden) => {
            return Ok(Approved::NotGranted {
                site_id: site_of_address(address),
            });
        }
        Err(e) => return Err(library_failed(e)),
    };
    match state
        .graphs()
        .with_rebuild(state, tenant.id, graph, |graph| {
            let drive = drive.id.clone();
            async move { graph.root(&drive).await }
        })
        .await
        .map(|(_, root)| root)
    {
        Ok(_) => {}
        Err(GraphError::Forbidden) => return Ok(Approved::NotGranted { site_id }),
        Err(e) => return Err(library_failed(e)),
    }
    let drive_id = drive.id.clone();
    let approved = db
        .approve_graph_library(&NewGraphLibrary {
            tenant: tenant.id,
            site_id,
            drive_id: drive.id,
            name: drive.name,
            web_url: drive.web_url,
            approved_by: by,
        })
        .await;
    let id = match approved {
        Ok(id) => id,
        // The approval that has it already, for the page to point at.
        Err(AccessError::Exists) => {
            let existing = db.graph_libraries().await.ok().and_then(|libraries| {
                libraries
                    .into_iter()
                    .find(|l| l.tenant == tenant.id && l.drive_id == drive_id)
                    .map(|l| l.id)
            });
            return Err(ApiError::LibraryApproved(existing));
        }
        Err(other) => return Err(other.into()),
    };
    if tenant.check_pending
        && let Err(e) = db.set_graph_check_pending(tenant.id, false).await
    {
        eprintln!("sharecraft-server: a connection's pending check could not be cleared: {e}");
    }
    let libraries = db
        .graph_libraries()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let library = libraries
        .iter()
        .find(|l| l.id == id)
        .ok_or(ApiError::Unavailable)?;
    record(
        state,
        tenant_event(
            "graph_library.approved",
            by,
            json!({ "library": library.name, "tenant": tenant.name }),
        ),
    )
    .await;
    Ok(Approved::Library(library_out(
        library,
        Some(&tenant.name),
        &[],
    )))
}

/// `DELETE /api/settings/microsoft365/libraries/{id}`: withdraws the approval, for
/// administrators; `404` when there is none. The ShareCraft libraries connected through it stop
/// as `not_connected` and keep what they show; they are not connected again by approving the
/// library again. Answers `{stopped}`. Recorded as `graph_library.withdrawn`.
pub(crate) async fn withdraw_library(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    let db = state.db();
    let library = db
        .graph_libraries()
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .into_iter()
        .find(|l| l.id == id)
        .ok_or(ApiError::NotFound)?;
    // A connection racing the withdrawal can make it fail; trying again works.
    let stopped = db.withdraw_graph_library(id).await.map_err(|e| {
        eprintln!("sharecraft-server: an approval could not be withdrawn: {e}");
        ApiError::Busy
    })?;
    for library in &stopped {
        state.sources().forget_failures(*library);
    }
    let tenant = db
        .graph_tenant(library.tenant)
        .await
        .ok()
        .flatten()
        .map(|t| t.name);
    record(
        &state,
        tenant_event(
            "graph_library.withdrawn",
            signed.session.user.id,
            json!({ "library": library.name, "tenant": tenant, "stopped": stopped.len() }),
        ),
    )
    .await;
    Ok(Json(json!({ "stopped": stopped.len() })))
}

/// `POST /api/settings/microsoft365/libraries/{id}/check`: reads the approved library's top
/// folder again and answers what it found, in plain words: `{ok, reason, message}`, with the
/// site and client id when the grant is missing. For administrators; `404` when there is no
/// such approval.
pub(crate) async fn check_library(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    admin_only(&signed)?;
    let db = state.db();
    let library = db
        .graph_libraries()
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .into_iter()
        .find(|l| l.id == id)
        .ok_or(ApiError::NotFound)?;
    let tenant = db
        .graph_tenant(library.tenant)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let graph = graph_of(&state, tenant.id).await?;
    let checked = state
        .graphs()
        .with_rebuild(&state, tenant.id, graph, |graph| {
            let drive = library.drive_id.clone();
            async move { graph.root(&drive).await }
        })
        .await
        .map(|(_, root)| root);
    let found = match checked {
        Ok(_) => json!({
            "ok": true,
            "reason": "ok",
            "message": "ShareCraft can read this library.",
        }),
        Err(GraphError::Forbidden) => json!({
            "ok": false,
            "reason": "not_granted",
            "message": NOT_GRANTED,
            "site_id": library.site_id,
            "client_id": tenant.client_id,
        }),
        Err(GraphError::Unauthorized) => json!({
            "ok": false,
            "reason": "sign_in_failed",
            "message": SIGN_IN_REFUSED,
        }),
        Err(GraphError::NotFound) => json!({
            "ok": false,
            "reason": "gone",
            "message": "SharePoint cannot find this library any more. It may have been deleted or moved.",
        }),
        Err(GraphError::Offline | GraphError::Throttled { .. }) => json!({
            "ok": false,
            "reason": "offline",
            "message": "ShareCraft could not reach Microsoft 365. Try again in a moment.",
        }),
        Err(GraphError::Failed(sentence)) => json!({
            "ok": false,
            "reason": "failed",
            "message": sentence,
        }),
        Err(_) => json!({
            "ok": false,
            "reason": "failed",
            "message": "SharePoint gave an answer ShareCraft could not use. Try again later.",
        }),
    };
    Ok(Json(found))
}
