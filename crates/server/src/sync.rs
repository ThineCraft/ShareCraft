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
    #[allow(dead_code)]
    pub device: String,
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
                user: found.user,
                key: found.id,
                device: found.device,
            }),
            Ok(None) => Err(ApiError::NotSignedIn),
            Err(e) => Err(ApiError::unavailable(&e)),
        }
    }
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
