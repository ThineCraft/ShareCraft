//! Signing in with a work or school Microsoft account: the administrator's settings, and what
//! the sign-in page is told. The client secret is written to the secret store and never comes
//! back.

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, header};
use records::MicrosoftSigninSettings;
use serde::Deserialize;
use serde_json::{Value, json};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use super::nodes::rfc3339;
use super::settings::{admin_only, graph_bases, parse_expiry};
use super::{ApiError, JsonBody};
use crate::AppState;
use crate::auth::Signed;
use crate::deployment::Deployment;
use crate::entra::USER_ROLE;
use crate::graph::http_client;
use crate::graph_auth::is_guid;

/// What the client secret is sealed for in the secret store.
pub(crate) const SECRET_CONTEXT: &[u8] = b"sharecraft microsoft sign-in client secret";
/// The cookie (before [`Deployment::named_cookie`]) that asks for a quiet sign-in: one the
/// person did not have to ask for.
pub(crate) const QUIET_COOKIE: &str = "sharecraft_ms";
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
    client_secret: Option<String>,
    secret_expires: Option<String>,
    session_hours: i64,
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
/// secret_expires?, session_hours}`: saves the settings, for administrators. Microsoft is asked
/// for the tenant's signing keys first, so that a wrong tenant ID is refused and nothing kept.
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
        .as_deref()
        .is_some_and(|s| s.is_empty() || s.len() > MAX_CLIENT_SECRET)
    {
        return Err(ApiError::MicrosoftSigninInvalid);
    }
    let kept = saved_settings(&state).await?.and_then(|s| s.secret);
    if change.enabled && change.client_secret.is_none() && kept.is_none() {
        return Err(ApiError::MicrosoftSigninIncomplete);
    }

    let bases = graph_bases(&state)?;
    let client = http_client().map_err(|_| ApiError::Unavailable)?;
    state
        .entra_keys()
        .check_tenant(&client, &bases, &tenant)
        .await
        .map_err(|_| ApiError::MicrosoftSigninCheckFailed)?;

    let db = state.db();
    let stored = match &change.client_secret {
        Some(secret) => Some(
            state
                .secret_store()
                .put(db, secret.as_bytes(), SECRET_CONTEXT)
                .await
                .map_err(|e| ApiError::secret(&e))?,
        ),
        None => None,
    };
    let saved = db
        .put_microsoft_signin_settings(
            signed.session.user.id,
            &MicrosoftSigninSettings {
                enabled: change.enabled,
                tenant_id,
                client_id,
                // `None` here would clear the saved secret.
                secret: stored.or(kept),
                secret_expires,
                session_hours,
                last_outcome: None,
                last_outcome_at: None,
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

/// Whether the request carries the cookie `name`.
fn has_cookie(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .any(|(found, _)| found == name)
}

/// `GET /api/auth/microsoft`: what the sign-in page is told, signed in or not. `enabled`: offer
/// Microsoft sign-in. `quiet`: try it without asking, because this browser used it before.
pub(crate) async fn offered(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let enabled = active_settings(&state).await?.is_some();
    let cookie = state.deployment().named_cookie(QUIET_COOKIE);
    let quiet = enabled && has_cookie(&headers, &cookie);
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
    fn a_cookie_is_found_only_by_its_whole_name() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "a=1; __Host-sharecraft_ms=1".parse().unwrap(),
        );
        assert!(has_cookie(&headers, "__Host-sharecraft_ms"));
        assert!(!has_cookie(&headers, "sharecraft_ms"));
    }
}
