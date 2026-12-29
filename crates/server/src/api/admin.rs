//! Managing people and sites (restoring and purging deleted sites). Administrators only.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use collab_core::ids::{NodeId, UserId};
use records::{AdminSite, BIN_DAYS, MicrosoftLink, NewUser, SourceState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::microsoft_signin::cleared_quiet_cookie;
use super::nodes::rfc3339;
use super::{
    ApiError, JsonBody, after_account_disabled, after_key_removed, after_sign_out, parse_id,
    to_completion,
};
use crate::AppState;
use crate::acme::HttpsStatus;
use crate::auth::Signed;
use crate::tree;

/// Refuses everyone but administrators, before any other work. The records layer checks again.
fn require_admin(signed: &Signed) -> Result<(), ApiError> {
    if signed.session.user.is_admin {
        Ok(())
    } else {
        Err(ApiError::Forbidden)
    }
}

/// One row of `GET /api/admin/users`.
#[derive(Serialize)]
pub(crate) struct Person {
    id: String,
    email: String,
    name: String,
    is_admin: bool,
    disabled: bool,
    /// When the account was made (RFC 3339).
    created_at: Option<String>,
    /// When it last signed in; `null` if it never has.
    last_sign_in: Option<String>,
    /// How many sessions it has open now (devices or browsers signed in).
    sessions: i64,
    /// `linked` to a Microsoft account, or `connect_next`: marked to be at its next Microsoft
    /// sign-in; `null` for neither.
    microsoft: Option<&'static str>,
    /// Whether it can sign in with a password.
    has_password: bool,
}

/// `GET /api/admin/users`: every account, with when it was made and last signed in.
pub(crate) async fn users(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Vec<Person>>, ApiError> {
    require_admin(&signed)?;
    let users = state
        .db()
        .users()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let times = state
        .db()
        .account_times()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let sessions = state
        .db()
        .open_session_counts()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let links = state
        .db()
        .microsoft_links()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let passwords = state
        .db()
        .accounts_with_password()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    Ok(Json(
        users
            .into_iter()
            .map(|user| {
                let (created, last) = times.get(&user.id).copied().unzip();
                Person {
                    id: user.id.0.to_string(),
                    email: user.email,
                    name: user.name,
                    is_admin: user.is_admin,
                    disabled: user.disabled,
                    created_at: rfc3339(created),
                    last_sign_in: rfc3339(last.flatten()),
                    sessions: sessions.get(&user.id).copied().unwrap_or(0),
                    microsoft: links.get(&user.id).map(|link| match link {
                        MicrosoftLink::Linked => "linked",
                        MicrosoftLink::ConnectNext => "connect_next",
                    }),
                    has_password: passwords.contains(&user.id),
                }
            })
            .collect(),
    ))
}

/// The body of `POST /api/admin/users`. No `Debug`: it holds a password.
#[derive(Deserialize)]
pub(crate) struct NewPerson {
    email: String,
    name: String,
    password: String,
    #[serde(default)]
    is_admin: bool,
}

/// `POST /api/admin/users`: creates an account.
pub(crate) async fn create(
    State(state): State<AppState>,
    signed: Signed,
    JsonBody(new): JsonBody<NewPerson>,
) -> Result<Response, ApiError> {
    require_admin(&signed)?;
    let user = state
        .db()
        .create_user(
            Some(signed.session.user.id),
            NewUser {
                email: &new.email,
                name: &new.name,
                password: &new.password,
                is_admin: new.is_admin,
            },
        )
        .await?;
    let body = Json(serde_json::json!({ "id": user.id.0.to_string() }));
    Ok((StatusCode::CREATED, body).into_response())
}

/// `POST /api/admin/users/{id}/disable`: disables an account and ends its sessions.
pub(crate) async fn disable(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    require_admin(&signed)?;
    let user = UserId(parse_id(&id)?);
    let actor = signed.session.user.id;
    // On its own task, so that a disabled account is removed even if the request is cancelled.
    to_completion(async move {
        state.db().set_disabled(actor, user, true).await?;
        after_account_disabled(&state, user);
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/admin/users/{id}/enable`: re-enables an account.
pub(crate) async fn enable(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    require_admin(&signed)?;
    let user = UserId(parse_id(&id)?);
    state
        .db()
        .set_disabled(signed.session.user.id, user, false)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `POST /api/admin/users/{id}/admin`.
#[derive(Deserialize)]
pub(crate) struct AdminFlag {
    is_admin: bool,
}

/// `POST /api/admin/users/{id}/admin {is_admin}`: makes the account an administrator or takes
/// that away (`409 last_admin` for the last enabled administrator). Administrators only.
pub(crate) async fn set_admin(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(flag): JsonBody<AdminFlag>,
) -> Result<StatusCode, ApiError> {
    require_admin(&signed)?;
    let user = UserId(parse_id(&id)?);
    state
        .db()
        .set_admin(signed.session.user.id, user, flag.is_admin)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
/// The body of `POST /api/admin/users/{id}/password`. No `Debug`: it holds a password.
#[derive(Deserialize)]
pub(crate) struct NewPassword {
    password: String,
}

/// Tells the rooms what signing an account out everywhere ended: its sessions' connections, and
/// those its PCs' room passes opened.
fn after_signed_out(state: &AppState, ended: &records::SignedOut) {
    for session in &ended.sessions {
        after_sign_out(state, *session);
    }
    for key in &ended.keys {
        after_key_removed(state, *key);
    }
}

/// `POST /api/admin/users/{id}/password {password}`: sets a new password for the account and
/// signs it out everywhere (`422 weak_password` outside the rule). Answers
/// `{sessions_ended}`. Administrators only.
pub(crate) async fn set_password(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(new): JsonBody<NewPassword>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&signed)?;
    let user = UserId(parse_id(&id)?);
    let actor = signed.session.user.id;
    let ended = to_completion(async move {
        let ended = state.db().set_password(actor, user, &new.password).await?;
        after_signed_out(&state, &ended);
        Ok(ended)
    })
    .await?;
    Ok(Json(json!({ "sessions_ended": ended.sessions.len() })))
}

/// `POST /api/admin/users/{id}/sign-out`: ends every session of the account, wherever it is
/// signed in. Answers `{sessions_ended}`. Administrators only.
pub(crate) async fn sign_out(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&signed)?;
    let user = UserId(parse_id(&id)?);
    let actor = signed.session.user.id;
    let ended = to_completion(async move {
        let ended = state.db().sign_out_everywhere(actor, user).await?;
        after_signed_out(&state, &ended);
        Ok(ended)
    })
    .await?;
    Ok(Json(json!({ "sessions_ended": ended.sessions.len() })))
}

/// The body of `PUT /api/admin/users/{id}/microsoft/connect-next`.
#[derive(Deserialize)]
pub(crate) struct ConnectNext {
    on: bool,
}

/// `PUT /api/admin/users/{id}/microsoft/connect-next {on}`: marks the account to be linked at
/// the next Microsoft sign-in with its email, or takes the mark away (`409
/// microsoft_already_linked` for marking an account that is linked). Administrators only.
pub(crate) async fn microsoft_connect_next(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    JsonBody(wanted): JsonBody<ConnectNext>,
) -> Result<StatusCode, ApiError> {
    require_admin(&signed)?;
    let user = UserId(parse_id(&id)?);
    state
        .db()
        .set_microsoft_connect_next(signed.session.user.id, user, wanted.on)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/admin/users/{id}/microsoft`: removes the account's Microsoft link and ends the
/// sessions started with Microsoft (`404` when it has no link, `409 microsoft_only_sign_in` on
/// the caller's own account when it has no password). Removing your own also clears this
/// browser's quiet-return cookie, so that it is not sent back to Microsoft unasked.
/// Administrators only.
pub(crate) async fn remove_microsoft_link(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    require_admin(&signed)?;
    let user = UserId(parse_id(&id)?);
    let actor = signed.session.user.id;
    // A password is never taken away, so this cannot change before the link goes.
    if user == actor
        && !state
            .db()
            .has_password(actor)
            .await
            .map_err(|e| ApiError::unavailable(&e))?
    {
        return Err(ApiError::MicrosoftOnlySignIn);
    }
    let quiet_cookie = cleared_quiet_cookie(state.deployment());
    // On its own task, so that what an ended session had open closes even if the request is
    // cancelled.
    to_completion(async move {
        let ended = state
            .db()
            .remove_microsoft_link(actor, user)
            .await?
            .ok_or(ApiError::NotFound)?;
        for session in ended {
            after_sign_out(&state, session);
        }
        Ok(())
    })
    .await?;
    let mut response = StatusCode::NO_CONTENT.into_response();
    if user == actor
        && let Ok(cookie) = HeaderValue::from_str(&quiet_cookie)
    {
        response.headers_mut().append(SET_COOKIE, cookie);
    }
    Ok(response)
}

/// One row of `GET /api/admin/sites`.
#[derive(Serialize)]
pub(crate) struct SiteRow {
    id: String,
    name: String,
    /// `active`, `archived` or `deleted` (a deleted site may also be archived: it comes back so).
    state: &'static str,
    /// `team` or `communication`.
    kind: &'static str,
    is_hub: bool,
    /// The hub it joined, `{id, name}`.
    hub: Option<Value>,
    /// Bytes held by every version of every item, live and in its bins.
    used: u64,
    /// Its quota in bytes; `null` for no limit.
    quota: Option<u64>,
    /// How many people own it.
    owners: i64,
    /// For a deleted site, `{at, by}`: when, and the name of whoever deleted it.
    deleted: Option<Value>,
    /// For a deleted site, when it will be purged: 93 days after it was deleted.
    purge_at: Option<String>,
    /// For a restored site whose name was taken meanwhile, the name it had.
    #[serde(skip_serializing_if = "Option::is_none")]
    renamed_from: Option<String>,
}

impl SiteRow {
    fn of(site: AdminSite) -> SiteRow {
        let state = match (site.deleted_at, site.archived) {
            (Some(_), _) => "deleted",
            (None, true) => "archived",
            (None, false) => "active",
        };
        SiteRow {
            id: site.id.0.to_string(),
            name: site.name,
            state,
            kind: site.kind.as_str(),
            is_hub: site.is_hub,
            hub: site
                .hub
                .map(|(id, name)| json!({ "id": id.0.to_string(), "name": name })),
            used: site.used,
            quota: site.quota,
            owners: site.owners,
            deleted: site
                .deleted_at
                .map(|at| json!({ "at": rfc3339(Some(at)), "by": site.deleted_by })),
            purge_at: rfc3339(
                site.deleted_at
                    .map(|at| at + time::Duration::days(BIN_DAYS)),
            ),
            renamed_from: None,
        }
    }
}

/// Every site that is not purged, as the administrators' Sites page lists it.
async fn site_rows(state: &AppState) -> Result<Vec<SiteRow>, ApiError> {
    Ok(state
        .db()
        .admin_sites()
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .into_iter()
        .map(SiteRow::of)
        .collect())
}

/// `GET /api/admin/sites`: every site, live, archived or deleted (not purged), by name, with its
/// `state`, `kind`, `is_hub`, `hub`, `used`, `quota`, number of `owners`, and for a deleted
/// site `deleted {at, by}` and `purge_at`. Administrators only.
pub(crate) async fn sites(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Vec<SiteRow>>, ApiError> {
    require_admin(&signed)?;
    Ok(Json(site_rows(&state).await?))
}

/// The query of `GET /api/admin/events`.
#[derive(Deserialize)]
pub(crate) struct EventsQuery {
    /// Comma-separated kind prefixes, such as `session.,sign_in.`.
    kinds: Option<String>,
    /// An account id: events it did or that were done to it.
    person: Option<String>,
    /// The `next` of the previous page.
    before: Option<i64>,
    /// Only events newer than this id: live mode's "what came since".
    after: Option<i64>,
    /// Only events from the last this many days (1 to 3650).
    days: Option<i64>,
    /// 1 to 200; 50 when absent.
    limit: Option<i64>,
    /// A node id: only events about it (a connected library's syncs, for one).
    node: Option<String>,
}

/// At most this many kind prefixes in one query.
const MAX_KIND_PREFIXES: usize = 16;

/// The kind prefixes of `text`: each 1 to 40 of `a-z`, `_` and `.`; `None` for any other.
fn kind_prefixes(text: Option<&str>) -> Option<Vec<String>> {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return Some(Vec::new());
    };
    let prefixes: Vec<String> = text.split(',').map(str::to_owned).collect();
    let fits = |p: &String| {
        (1..=40).contains(&p.len())
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_' || b == b'.')
    };
    (prefixes.len() <= MAX_KIND_PREFIXES && prefixes.iter().all(fits)).then_some(prefixes)
}

/// `{id, name}` of an account named in an API answer.
pub(crate) fn party(party: Option<(UserId, String)>) -> Value {
    party.map_or(
        Value::Null,
        |(id, name)| json!({ "id": id.0.to_string(), "name": name }),
    )
}

/// `GET /api/admin/events?kinds=&person=&node=&before=&after=&days=&limit=`: a page of the event log for the
/// activity log, newest first: `{events, next}`, each event `{id, at, kind, actor, subject,
/// node, detail}` (`actor` and `subject` as `{id, name}`, `node` as `{id, name, kind}`, any of
/// them `null`). `next` is the `before` of the following page, `null` after the last.
/// `422 invalid_request` for a query out of range. Administrators only.
pub(crate) async fn events(
    State(state): State<AppState>,
    signed: Signed,
    query: Result<axum::extract::Query<EventsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&signed)?;
    let axum::extract::Query(query) = query.map_err(|_| ApiError::BadRequest)?;
    let limit = query.limit.unwrap_or(50);
    let kinds = kind_prefixes(query.kinds.as_deref()).ok_or(ApiError::InvalidRequest)?;
    let person = match query.person.as_deref().filter(|p| !p.is_empty()) {
        Some(id) => Some(UserId(parse_id(id)?)),
        None => None,
    };
    let node = match query.node.as_deref().filter(|n| !n.is_empty()) {
        Some(id) => Some(NodeId(parse_id(id)?)),
        None => None,
    };
    let days_ok = query.days.is_none_or(|d| (1..=3650).contains(&d));
    if !(1..=records::EVENT_PAGE_MAX).contains(&limit)
        || !days_ok
        || query.before.is_some_and(|b| b < 1)
        || query.after.is_some_and(|a| a < 0)
    {
        return Err(ApiError::InvalidRequest);
    }
    let since = query
        .days
        .map(|d| time::OffsetDateTime::now_utc() - time::Duration::days(d));
    let page = state
        .db()
        .event_page(&records::EventQuery {
            kinds,
            person,
            before: query.before,
            after: query.after,
            since,
            node,
            limit: limit + 1,
        })
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let more = page.len() > usize::try_from(limit).unwrap_or(usize::MAX);
    let shown: Vec<records::LoggedEvent> = page
        .into_iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .collect();
    let next = if more {
        shown.last().map(|e| e.id)
    } else {
        None
    };
    let events: Vec<Value> = shown
        .into_iter()
        .map(|event| {
            json!({
                "id": event.id,
                "at": rfc3339(Some(event.at)),
                "kind": event.kind,
                "actor": party(event.actor),
                "subject": party(event.subject),
                "node": event.node.map_or(Value::Null, |(id, name, kind)| {
                    json!({ "id": id.to_string(), "name": name, "kind": kind })
                }),
                "detail": event.detail,
            })
        })
        .collect();
    Ok(Json(json!({ "events": events, "next": next })))
}

/// How far back the sign-in heatmap looks, in days.
const HEATMAP_DAYS: i64 = 30;

/// `GET /api/admin/sign-in-hours`: sign-ins and refused sign-ins of the last thirty days by
/// weekday and hour, in the organisation's default time zone, as `{time_zone, days, hours:
/// [{dow, hour, sign_ins, failed}]}` (`dow` 1 Monday to 7 Sunday; empty hours left out).
/// Administrators only.
pub(crate) async fn sign_in_hours(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Value>, ApiError> {
    require_admin(&signed)?;
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    let time_zone = db.regional_defaults().await.map_err(unavailable)?.time_zone;
    let since = time::OffsetDateTime::now_utc() - time::Duration::days(HEATMAP_DAYS);
    let hours = db
        .sign_in_hours(since, &time_zone)
        .await
        .map_err(unavailable)?;
    let hours: Vec<Value> = hours
        .iter()
        .map(
            |h| json!({ "dow": h.dow, "hour": h.hour, "sign_ins": h.sign_ins, "failed": h.failed }),
        )
        .collect();
    Ok(Json(
        json!({ "time_zone": time_zone, "days": HEATMAP_DAYS, "hours": hours }),
    ))
}
/// How many days of sign-in activity the overview shows.
const OVERVIEW_DAYS: u16 = 14;
/// An administrator who has not signed in for this many days is counted as stale.
const STALE_ADMIN_DAYS: i64 = 90;
/// How many of the largest sites the overview names.
const OVERVIEW_TOP_SITES: usize = 5;

/// `GET /api/admin/overview`: the figures on the Admin centre's first page. `people` (`total`,
/// `admins`, `disabled`, `never_signed_in`, `stale_admins`: enabled administrators without
/// a sign-in for 90 days), `blocked_types` (how many file types are blocked), `requests_open` (across the organisation),
/// `sites` (`active`, `archived`, `deleted`, `hubs`, `used` bytes, and the `top` five by
/// bytes used, live or archived, as `{id, name, used, quota}`), `quarantine` (files held),
/// `sharing` (`anyone_links`, `anyone_link_max_days`), `scanner` (whether one is set) and
/// `sign_ins`: one row per day for the last fourteen days, oldest first, as `{day, sign_ins,
/// failed, locked}`, `microsoft_signin_secret` (`{expires}` while that secret has run out or
/// does within 30 days, else null), `sources`: `{total, failing, waiting}` for the connected libraries in live
/// sites, and `https` (ShareCraft's own HTTPS, see [`https_figures`]). Administrators only.
pub(crate) async fn overview(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Value>, ApiError> {
    require_admin(&signed)?;
    let db = state.db();
    let unavailable = |e: records::DbError| ApiError::unavailable(&e);
    let accounts = db.account_figures().await.map_err(unavailable)?;
    let sites = site_rows(&state).await?;
    let held = db.quarantine_list().await.map_err(unavailable)?.len();
    let sharing = db.sharing_settings().await.map_err(unavailable)?;
    let scanner = db.scanner_settings().await.map_err(unavailable)?;
    let blocked = db
        .org_policy()
        .await
        .map_err(unavailable)?
        .blocked_file_types
        .len();
    // Enabled administrators who have not signed in for 90 days, or never have.
    let stale_before = time::OffsetDateTime::now_utc() - time::Duration::days(STALE_ADMIN_DAYS);
    let times = db.account_times().await.map_err(unavailable)?;
    let stale_admins = db
        .users()
        .await
        .map_err(unavailable)?
        .iter()
        .filter(|user| user.is_admin && !user.disabled)
        .filter(|user| {
            times
                .get(&user.id)
                .and_then(|(_, last)| *last)
                .is_none_or(|last| last < stale_before)
        })
        .count();
    let today = time::OffsetDateTime::now_utc().date();
    let days = db
        .sign_in_days(today, OVERVIEW_DAYS)
        .await
        .map_err(unavailable)?;

    // Connected libraries: how many, and how many need someone (refused, failed or with
    // changes that could not be written) or wait on their storage. Archived sites are paused.
    let connected = db.connected_libraries().await.map_err(unavailable)?;
    let live_sources = connected.iter().filter(|c| !c.site_archived);
    let failing = live_sources
        .clone()
        .filter(|c| {
            matches!(c.state, SourceState::NotConnected | SourceState::Failed)
                || c.writes_failed > 0
        })
        .count();
    // Overdue: in step or syncing, yet not checked for three of its intervals (at least 15
    // minutes), as the Connected libraries page judges it.
    let now = time::OffsetDateTime::now_utc();
    let overdue = |c: &records::ConnectedLibrary| {
        matches!(c.state, SourceState::Ok | SourceState::Syncing)
            && c.last_checked_at.is_some_and(|checked| {
                let allowed = (3 * i64::from(c.poll_seconds)).max(900);
                now - checked > time::Duration::seconds(allowed)
            })
    };
    let waiting = live_sources
        .filter(|c| c.state == SourceState::RateLimited || c.write_state != "ok" || overdue(c))
        .count();

    // Microsoft 365 connections whose client secret has run out or soon will.
    let tenants = db.graph_tenants().await.map_err(unavailable)?;
    let secrets: Vec<Value> = tenants
        .iter()
        .filter_map(|tenant| {
            let (status, _) = super::settings::secret_standing(tenant.secret_expires, today, false);
            matches!(status, "expired" | "expires_soon").then(|| {
                json!({
                    "name": tenant.name,
                    "expires": tenant.secret_expires.map(|date| date.to_string()),
                    "status": status,
                })
            })
        })
        .collect();

    // The Microsoft sign-in secret, when it has run out or soon will.
    let microsoft_signin_secret = db
        .microsoft_signin_settings()
        .await
        .map_err(unavailable)?
        .and_then(|settings| super::microsoft_signin::expiring(&settings, today))
        .map(|date| json!({ "expires": date.to_string() }));

    let count = |wanted: &str| sites.iter().filter(|site| site.state == wanted).count();
    let mut live: Vec<&SiteRow> = sites
        .iter()
        .filter(|site| site.state != "deleted")
        .collect();
    live.sort_by(|a, b| b.used.cmp(&a.used).then_with(|| a.name.cmp(&b.name)));
    let top: Vec<Value> = live
        .iter()
        .take(OVERVIEW_TOP_SITES)
        .map(|site| json!({ "id": site.id, "name": site.name, "used": site.used, "quota": site.quota }))
        .collect();
    let used: u64 = sites.iter().map(|site| site.used).sum();
    let sign_ins: Vec<Value> = days
        .iter()
        .map(|day| {
            json!({
                "day": day.day.to_string(),
                "sign_ins": day.sign_ins,
                "failed": day.failed,
                "locked": day.locked,
            })
        })
        .collect();
    Ok(Json(json!({
        "people": {
            "total": accounts.people,
            "admins": accounts.admins,
            "disabled": accounts.disabled,
            "never_signed_in": accounts.never_signed_in,
            "stale_admins": stale_admins,
        },
        "blocked_types": blocked,
        "requests_open": accounts.open_requests,
        "sites": {
            "active": count("active"),
            "archived": count("archived"),
            "deleted": count("deleted"),
            "hubs": sites.iter().filter(|site| site.is_hub && site.state != "deleted").count(),
            "used": used,
            "top": top,
        },
        "quarantine": held,
        "sharing": {
            "anyone_links": sharing.anyone_links,
            "anyone_link_max_days": sharing.anyone_link_max_days,
        },
        "scanner": scanner.url.is_some(),
        "sign_ins": sign_ins,
        "sources": { "total": connected.len(), "failing": failing, "waiting": waiting },
        "secrets": secrets,
        "microsoft_signin_secret": microsoft_signin_secret,
        "microsoft365_connections": tenants.len(),
        "https": https_figures(&state.https_status()),
    })))
}

/// The overview's `https`: `{mode, expires, last_error}`, and `last_attempt` once a certificate
/// has been asked for. Dates are `YYYY-MM-DD`; `last_error` is the logged reason.
fn https_figures(status: &HttpsStatus) -> Value {
    let day = |at: time::OffsetDateTime| at.date().to_string();
    let mut figures = json!({
        "mode": status.mode,
        "expires": status.expires.map(day),
        "last_error": status.last_error,
    });
    if let (Some(at), Some(object)) = (status.last_attempt, figures.as_object_mut()) {
        object.insert("last_attempt".to_owned(), day(at).into());
    }
    figures
}

/// `POST /api/admin/sites/{id}/restore`: restores the deleted site as it was (see
/// [`tree::restore_site`]), recorded as `site.restored`. Answers its row of
/// `GET /api/admin/sites`, with `renamed_from` when its name had been taken meanwhile.
/// Administrators only; `409 not_deleted` for a site that is not deleted; `404` for anything
/// but a site not purged.
pub(crate) async fn restore_site(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<SiteRow>, ApiError> {
    require_admin(&signed)?;
    let site = NodeId(parse_id(&id)?);
    let actor = signed.session.user;
    let applied = {
        let state = state.clone();
        to_completion(async move { Ok(tree::restore_site(&state, &actor, site).await?) }).await?
    };
    let mut row = site_rows(&state)
        .await?
        .into_iter()
        .find(|row| row.id == site.0.to_string())
        .ok_or(ApiError::NotFound)?;
    row.renamed_from = applied.renamed.map(|(_, from)| from);
    Ok(Json(row))
}

/// `DELETE /api/admin/sites/{id}`: purges the deleted site now (see [`tree::purge_site`]),
/// recorded as `site.purged`. Administrators only; `409 not_deleted` for a site that is not
/// deleted; `404` for anything but a site not purged. Answers `204`.
pub(crate) async fn purge_site(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    require_admin(&signed)?;
    let site = NodeId(parse_id(&id)?);
    let actor = signed.session.user;
    to_completion(async move { Ok(tree::purge_site(&state, Some(&actor), site).await?) }).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/admin/sources`: every connected library in a live site, by site and then library,
/// as `{libraries: [{library: {id, name}, site: {id, name, archived}, kind, mode, state, place,
/// via, last_checked_at, last_synced_at, last_error, retry_at, next_check_at, files, bytes,
/// hidden, hidden_by, poll_seconds, write_state, write_error, connected_by, writes_pending,
/// writes_failed}]}`. `place` says where it reads from and never holds a secret. Administrators
/// only.
pub(crate) async fn sources(
    State(state): State<AppState>,
    signed: Signed,
) -> Result<Json<Value>, ApiError> {
    require_admin(&signed)?;
    let libraries = state
        .db()
        .connected_libraries()
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let libraries: Vec<Value> = libraries
        .iter()
        .map(|c| {
            json!({
                "library": { "id": c.library.0.to_string(), "name": c.library_name },
                "site": { "id": c.site.0.to_string(), "name": c.site_name, "archived": c.site_archived },
                "kind": c.kind.as_str(),
                "mode": c.mode.as_str(),
                "state": c.state.as_str(),
                "place": c.place,
                "via": c.via,
                "last_checked_at": rfc3339(c.last_checked_at),
                "last_synced_at": rfc3339(c.last_synced_at),
                "last_error": c.last_error,
                "retry_at": rfc3339(c.retry_at),
                "next_check_at": rfc3339(c.next_check_at),
                "files": c.files,
                "bytes": c.bytes,
                "hidden": c.hidden,
                "hidden_by": c.hidden_detail,
                "poll_seconds": c.poll_seconds,
                "write_state": c.write_state,
                "write_error": c.write_error,
                "connected_by": c.connected_by,
                "writes_pending": c.writes_pending,
                "writes_failed": c.writes_failed,
            })
        })
        .collect();
    Ok(Json(json!({ "libraries": libraries })))
}

/// `GET /api/admin/sources/{id}/changes`: the changes made in ShareCraft that are waiting to be
/// written to the library's storage, failed first: `{changes: [{node, name, what, state, error,
/// attempts, next_try_at, since, by}]}`, at most 200. Administrators only; `400` for an id that
/// is not one, an empty list for a library with nothing waiting.
pub(crate) async fn source_changes(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&signed)?;
    let library = NodeId(parse_id(&id)?);
    let changes = state
        .db()
        .waiting_changes(library)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let changes: Vec<Value> = changes
        .iter()
        .map(|c| {
            json!({
                "node": c.node.0.to_string(),
                "name": c.name,
                "what": c.what,
                "state": c.state,
                "error": c.error,
                "attempts": c.attempts,
                "next_try_at": rfc3339(c.next_try_at),
                "since": rfc3339(Some(c.since)),
                "by": c.by,
            })
        })
        .collect();
    Ok(Json(json!({ "changes": changes })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_figures_give_dates_as_days() {
        let at = |seconds| time::OffsetDateTime::from_unix_timestamp(seconds).ok();
        let status = HttpsStatus {
            mode: "acme",
            expires: at(1_799_107_200),
            last_error: Some("timeout".to_owned()),
            last_attempt: at(1_798_502_399),
        };
        assert_eq!(
            https_figures(&status),
            json!({
                "mode": "acme",
                "expires": "2027-01-05",
                "last_error": "timeout",
                "last_attempt": "2026-12-28",
            })
        );
    }
}
