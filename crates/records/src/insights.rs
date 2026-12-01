//! Figures for the administrators' Admin centre: account counts, sign-in activity by day and the
//! latest sign-in of each account. Read from the accounts and the event log; nothing is written.

use std::collections::HashMap;

use collab_core::ids::UserId;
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
    /// Sign-ins refused for a known account (wrong password or disabled).
    pub failed: i64,
    /// Accounts or addresses locked out by the sign-in throttle.
    pub locked: i64,
}

impl Db {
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
                    count(*) filter (where kind = 'sign_in.failed'), \
                    count(*) filter (where kind = 'sign_in.locked') \
             from events \
             where kind in ('session.started', 'sign_in.failed', 'sign_in.locked') \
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
