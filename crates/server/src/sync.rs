//! Who is calling the sync interface (`/api/sync/`): DriveCraft, with the key of one PC. The
//! key travels as `Authorization: Bearer`; a session cookie is never looked at here, so a
//! browser page cannot be tricked into calling these routes with the person's cookie (design
//! 5.1). The device key is accepted on `/api/sync/` paths only because only these routes ask
//! for a [`SyncCaller`] (and, later, the upload routes).

use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use collab_core::ids::UserId;
use records::Db;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;
pub(crate) use crate::sync_runs::RunTag;

/// The organisation-wide setting that switches desktop sync on or off. Unset means on.
pub(crate) const DESKTOP_SYNC: &str = "desktop_sync";

/// A caller holding a device key that works. Rejects with `401 {"error":"not_signed_in"}` when
/// there is no key in `Authorization: Bearer`, or it is unknown, removed, expired, or belongs to
/// a disabled account, and with `403 {"error":"sync_off"}` while desktop sync is switched off.
/// Asking for it counts as a use of the key (see [`Db::device_key`]).
pub(crate) struct SyncCaller {
    /// The person the key signs in as.
    pub user: UserId,
    /// The key's id.
    #[allow(dead_code)]
    pub key: Uuid,
    /// The PC's name.
    pub device: String,
    /// The sync run the request belongs to, from `X-Sync-Run` (D261).
    pub run: Option<RunTag>,
}

/// The header that tags a write with its sync run.
const RUN_HEADER: &str = "x-sync-run";

/// The run named by `X-Sync-Run`, if the request has the header: `422 invalid_request` for a
/// value that is not a UUID.
fn run_of(headers: &HeaderMap, user: UserId, device: &str) -> Result<Option<RunTag>, ApiError> {
    let Some(value) = headers.get(RUN_HEADER) else {
        return Ok(None);
    };
    let id = value
        .to_str()
        .ok()
        .and_then(|text| Uuid::parse_str(text.trim()).ok())
        .ok_or(ApiError::InvalidRequest)?;
    Ok(Some(RunTag {
        user,
        device: device.to_owned(),
        id,
    }))
}

impl FromRequestParts<AppState> for SyncCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        if !sync_enabled(state.db()).await? {
            return Err(ApiError::SyncOff);
        }
        let key = bearer_key(&parts.headers).ok_or(ApiError::NotSignedIn)?;
        match state.db().device_key(key, OffsetDateTime::now_utc()).await {
            Ok(Some(found)) => Ok(SyncCaller {
                run: run_of(&parts.headers, found.user, &found.device)?,
                user: found.user,
                key: found.id,
                device: found.device,
            }),
            Ok(None) => Err(ApiError::NotSignedIn),
            Err(e) => Err(ApiError::unavailable(&e)),
        }
    }
}

tokio::task_local! {
    /// The name of the PC whose request is being served, while a write of the sync interface (or
    /// an upload with a device key) runs: the events it records carry it (see [`tag`]).
    static DEVICE: String;
}

/// Runs `work` as a request of the PC named `device`, if there is one: events recorded by it
/// carry `{device}` in their detail.
pub(crate) async fn with_device<F: std::future::Future>(
    device: Option<String>,
    work: F,
) -> F::Output {
    match device {
        Some(device) => DEVICE.scope(device, work).await,
        None => work.await,
    }
}

/// The name of the PC whose request is being served, if one is.
pub(crate) fn current_device() -> Option<String> {
    DEVICE.try_with(Clone::clone).ok()
}

/// `detail` of an event, with the name of the PC whose request is being served added as
/// `device` when one is (design 5.6: writes are recorded with the device name).
pub(crate) fn tag(mut detail: serde_json::Value) -> serde_json::Value {
    if let (Some(device), Some(fields)) = (current_device(), detail.as_object_mut()) {
        fields.insert("device".to_owned(), serde_json::Value::String(device));
    }
    detail
}

/// Who is calling `/api/uploads`: the person of a session cookie, or the person of a device key.
///
/// A request that carries `Authorization: Bearer` is a device-key request: its cookies are never
/// read, and the key must work (`401 not_signed_in` otherwise, never a fall back to the cookie)
/// while desktop sync is on (`403 sync_off`). A request with no such header is a browser's, and
/// goes through the session as ever (the `Origin` rule of the API still holds for it).
pub(crate) struct UploadCaller {
    /// The person.
    pub user: records::User,
    /// The PC's name, for a device key.
    pub device: Option<String>,
    /// The sync run of a device key's request (`X-Sync-Run`); a browser's has none.
    pub run: Option<RunTag>,
}

impl FromRequestParts<AppState> for UploadCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        if !has_bearer(&parts.headers) {
            let signed = crate::auth::Signed::from_request_parts(parts, state).await?;
            return Ok(UploadCaller {
                user: signed.session.user,
                device: None,
                run: None,
            });
        }
        let caller = SyncCaller::from_request_parts(parts, state).await?;
        match state.db().user(caller.user).await {
            Ok(Some(user)) => Ok(UploadCaller {
                user,
                device: Some(caller.device),
                run: caller.run,
            }),
            Ok(None) => Err(ApiError::NotSignedIn),
            Err(e) => Err(ApiError::unavailable(&e)),
        }
    }
}

/// Whether the request names a device key: it has an `Authorization: Bearer` header.
pub(crate) fn has_bearer(headers: &HeaderMap) -> bool {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
}

/// Whether desktop sync is on: the `desktop_sync` setting, on when it is not set.
pub(crate) async fn sync_enabled(db: &Db) -> Result<bool, ApiError> {
    match db.setting(DESKTOP_SYNC).await {
        Ok(value) => Ok(value.and_then(|v| v.as_bool()).unwrap_or(true)),
        Err(e) => Err(ApiError::unavailable(&e)),
    }
}

/// The key in the request's `Authorization: Bearer <key>` header.
fn bearer_key(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, key) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !key.trim().is_empty()).then(|| key.trim())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn the_key_is_read_from_a_bearer_header_only() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer_key(&headers), None);
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer scd_abc"));
        assert_eq!(bearer_key(&headers), Some("scd_abc"));
        headers.insert(AUTHORIZATION, HeaderValue::from_static("bearer scd_abc "));
        assert_eq!(bearer_key(&headers), Some("scd_abc"));
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Basic scd_abc"));
        assert_eq!(bearer_key(&headers), None);
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer "));
        assert_eq!(bearer_key(&headers), None);
    }
}
