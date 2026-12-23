//! Figures for the administrators' Admin centre: account counts, sign-in activity by day and the
//! latest sign-in of each account. Read from the accounts and the event log; nothing is written.

use std::collections::HashMap;

use collab_core::ids::{NodeId, UserId};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::{Db, DbError};

/// The accounts, counted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountFigures {
    pub people: i64,
    pub admins: i64,
    pub disabled: i64,
    /// Enabled accounts that have never signed in.
    pub never_signed_in: i64,
    /// Requests for access not yet decided, across the whole organisation.
    pub open_requests: i64,
}

/// One day of sign-ins (UTC).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignInDay {
    pub day: Date,
    /// Sessions started.
    pub sign_ins: i64,
    /// Sign-ins refused for a known account (wrong password or disabled), and refused Microsoft
    /// sign-ins.
    pub failed: i64,
    /// Accounts or addresses locked out by the sign-in throttle.
    pub locked: i64,
}

/// Sign-ins in one hour of one weekday, in the organisation's time zone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignInHour {
    /// ISO weekday: 1 Monday to 7 Sunday.
    pub dow: i32,
    /// Hour of the day, 0 to 23.
    pub hour: i32,
    /// Sessions started.
    pub sign_ins: i64,
    /// Sign-ins refused for a known account, and refused Microsoft sign-ins.
    pub failed: i64,
}
/// The most events one page of the activity log holds.
pub const EVENT_PAGE_MAX: i64 = 200;

/// What the activity log shows: newest first, before `before` (an event id) when given.
#[derive(Clone, Debug, Default)]
pub struct EventQuery {
    /// Kinds starting with any of these (such as `sign_in.`); every kind when empty.
    pub kinds: Vec<String>,
    /// Events this account did or that were done to it.
    pub person: Option<UserId>,
    pub before: Option<i64>,
    /// Only events newer than this event id (live mode asks for what came since).
    pub after: Option<i64>,
    /// Events at or after this time.
    pub since: Option<OffsetDateTime>,
    /// Only events about this node (a connected library's syncs, for one).
    pub node: Option<NodeId>,
    pub limit: i64,
}

/// One row of the activity log, with the names it mentions.
#[derive(Clone, Debug, PartialEq)]
pub struct LoggedEvent {
    pub id: i64,
    pub at: OffsetDateTime,
    pub kind: String,
    /// `(id, name)` of whoever did it.
    pub actor: Option<(UserId, String)>,
    /// `(id, name)` of the account acted on.
    pub subject: Option<(UserId, String)>,
    /// `(id, name, kind)` of the node it is about.
    pub node: Option<(Uuid, String, String)>,
    pub detail: serde_json::Value,
}

/// A `like` pattern matching what starts with `prefix`, its `\`, `%` and `_` taken literally.
fn like_prefix(prefix: &str) -> String {
    let mut pattern = String::with_capacity(prefix.len() + 2);
    for c in prefix.chars() {
        if matches!(c, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

impl Db {
    /// A page of the event log for the activity log, newest first: at most `query.limit`
    /// (1 to one more than [`EVENT_PAGE_MAX`], so a caller can tell whether more follow) events
    /// matching the query.
    pub async fn event_page(&self, query: &EventQuery) -> Result<Vec<LoggedEvent>, DbError> {
        let patterns: Vec<String> = query.kinds.iter().map(|k| like_prefix(k)).collect();
        type Row = (
            i64,
            OffsetDateTime,
            String,
            Option<Uuid>,
            Option<String>,
            Option<Uuid>,
            Option<String>,
            Option<Uuid>,
            Option<String>,
            Option<String>,
            serde_json::Value,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "select e.id, e.at, e.kind, e.actor, a.name, e.subject, s.name, \
                    n.id, n.name, n.kind, e.detail \
             from events e \
             left join users a on a.id = e.actor \
             left join users s on s.id = e.subject \
             left join nodes n on n.id = e.node_id \
             where (cardinality($1::text[]) = 0 or e.kind like any($1)) \
               and ($2::uuid is null or e.actor = $2 or e.subject = $2) \
               and ($3::bigint is null or e.id < $3) \
               and ($4::timestamptz is null or e.at >= $4) \
               and ($6::bigint is null or e.id > $6) \
               and ($7::uuid is null or e.node_id = $7) \
             order by e.id desc limit $5",
        )
        .bind(&patterns)
        .bind(query.person.map(|p| p.0))
        .bind(query.before)
        .bind(query.since)
        .bind(query.limit.clamp(1, EVENT_PAGE_MAX + 1))
        .bind(query.after)
        .bind(query.node.map(|n| n.0))
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    id,
                    at,
                    kind,
                    actor,
                    actor_name,
                    subject,
                    subject_name,
                    node,
                    node_name,
                    node_kind,
                    detail,
                )| {
                    LoggedEvent {
                        id,
                        at,
                        kind,
                        actor: actor.map(|a| (UserId(a), actor_name.unwrap_or_default())),
                        subject: subject.map(|s| (UserId(s), subject_name.unwrap_or_default())),
                        node: node.map(|n| {
                            (
                                n,
                                node_name.unwrap_or_default(),
                                node_kind.unwrap_or_default(),
                            )
                        }),
                        detail,
                    }
                },
            )
            .collect())
    }

    /// The accounts counted, and the open requests for access.
    pub async fn account_figures(&self) -> Result<AccountFigures, DbError> {
        let (people, admins, disabled, never, open): (i64, i64, i64, i64, i64) = sqlx::query_as(
            "select count(*), \
                    count(*) filter (where u.is_admin), \
                    count(*) filter (where u.disabled_at is not null), \
                    count(*) filter (where u.disabled_at is null and not exists ( \
                        select 1 from events e where e.kind = 'session.started' and e.subject = u.id)), \
                    (select count(*) from access_requests where decided_at is null) \
             from users u",
        )
        .fetch_one(self.pool())
        .await?;
        Ok(AccountFigures {
            people,
            admins,
            disabled,
            never_signed_in: never,
            open_requests: open,
        })
    }

    /// Sign-ins, refusals and lock-outs on each of the last `days` days (UTC) up to `today`,
    /// oldest first, a row for every day even when nothing happened.
    pub async fn sign_in_days(&self, today: Date, days: u16) -> Result<Vec<SignInDay>, DbError> {
        let days = days.max(1);
        let first = today - time::Duration::days(i64::from(days) - 1);
        let rows: Vec<(Date, i64, i64, i64)> = sqlx::query_as(
            "select (at at time zone 'UTC')::date as day, \
                    count(*) filter (where kind = 'session.started'), \
                    count(*) filter (where kind in ('sign_in.failed', 'sign_in.microsoft_refused')), \
                    count(*) filter (where kind = 'sign_in.locked') \
             from events \
             where kind in ('session.started', 'sign_in.failed', 'sign_in.microsoft_refused', \
                            'sign_in.locked') \
               and at >= ($1::date)::timestamp at time zone 'UTC' \
             group by 1",
        )
        .bind(first)
        .fetch_all(self.pool())
        .await?;
        let found: HashMap<Date, (i64, i64, i64)> = rows
            .into_iter()
            .map(|(day, ok, failed, locked)| (day, (ok, failed, locked)))
            .collect();
        let mut out = Vec::with_capacity(usize::from(days));
        let mut day = first;
        while day <= today {
            let (sign_ins, failed, locked) = found.get(&day).copied().unwrap_or_default();
            out.push(SignInDay {
                day,
                sign_ins,
                failed,
                locked,
            });
            let Some(next) = day.next_day() else { break };
            day = next;
        }
        Ok(out)
    }

    /// Sign-ins and refused sign-ins since `since`, counted by ISO weekday (1 Monday to 7
    /// Sunday) and hour (0 to 23) in `time_zone`, an IANA name already checked by
    /// [`crate::validate_time_zone`]. Hours with neither are left out.
    pub async fn sign_in_hours(
        &self,
        since: OffsetDateTime,
        time_zone: &str,
    ) -> Result<Vec<SignInHour>, DbError> {
        let rows: Vec<(i32, i32, i64, i64)> = sqlx::query_as(
            "select extract(isodow from at at time zone $2)::int, \
                    extract(hour from at at time zone $2)::int, \
                    count(*) filter (where kind = 'session.started'), \
                    count(*) filter (where kind in ('sign_in.failed', 'sign_in.microsoft_refused')) \
             from events \
             where kind in ('session.started', 'sign_in.failed', 'sign_in.microsoft_refused') \
               and at >= $1 \
             group by 1, 2 order by 1, 2",
        )
        .bind(since)
        .bind(time_zone)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|(dow, hour, sign_ins, failed)| SignInHour {
                dow,
                hour,
                sign_ins,
                failed,
            })
            .collect())
    }

    /// When each account last signed in and when it was created, by account.
    pub async fn account_times(
        &self,
    ) -> Result<HashMap<UserId, (OffsetDateTime, Option<OffsetDateTime>)>, DbError> {
        let rows: Vec<(Uuid, OffsetDateTime, Option<OffsetDateTime>)> = sqlx::query_as(
            "select u.id, u.created_at, \
                    (select max(e.at) from events e \
                     where e.kind = 'session.started' and e.subject = u.id) \
             from users u",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, created, last)| (UserId(id), (created, last)))
            .collect())
    }
}
