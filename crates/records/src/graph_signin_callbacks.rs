//! The mailbox of the browser sign-in (D125). A run that waits for Microsoft to send the browser
//! back has a row here, by the SHA-256 of its state. Whichever front end receives the redirect
//! delivers the code (or Microsoft's error) into the row once; the run's task, in the front end
//! that started the sign-in, takes it once and clears the code in the same statement. The
//! verifier and the nonce are never stored: they stay in the starting front end's memory.

use collab_core::ids::UserId;
use serde_json::Value;
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, DbError};

/// A sign-in that waits for the browser, as the callback sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingCallback {
    pub run: Uuid,
    pub started_by: UserId,
}

/// What the callback delivered, as the run's task takes it.
#[derive(Clone, PartialEq, Eq)]
pub enum Delivered {
    /// Microsoft sent a code.
    Code(String),
    /// Microsoft sent an error word and its AADSTS numbers.
    Error { error: String, codes: Vec<u64> },
}

impl std::fmt::Debug for Delivered {
    /// Leaves the code out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Delivered::Code(_) => f.write_str("Code([hidden])"),
            Delivered::Error { error, codes } => f
                .debug_struct("Error")
                .field("error", error)
                .field("codes", codes)
                .finish(),
        }
    }
}

impl Db {
    /// Opens the mailbox of a sign-in of `run`, started by `by`, whose state hashes to
    /// `state_hash`, until `expires_at`.
    pub async fn begin_signin_callback(
        &self,
        state_hash: &[u8; 32],
        run: Uuid,
        by: UserId,
        expires_at: OffsetDateTime,
    ) -> Result<(), DbError> {
        sqlx::query(
            "insert into graph_signin_callbacks (state_hash, run, started_by, expires_at) \
             values ($1, $2, $3, $4)",
        )
        .bind(&state_hash[..])
        .bind(run)
        .bind(by.0)
        .bind(expires_at)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The sign-in whose state hashes to `state_hash`, if it still waits at `now`: not
    /// delivered, not expired.
    pub async fn waiting_signin_callback(
        &self,
        state_hash: &[u8; 32],
        now: OffsetDateTime,
    ) -> Result<Option<WaitingCallback>, DbError> {
        let row = sqlx::query(
            "select run, started_by from graph_signin_callbacks \
             where state_hash = $1 and arrived_at is null and expires_at > $2",
        )
        .bind(&state_hash[..])
        .bind(now)
        .fetch_optional(self.pool())
        .await?;
        Ok(match row {
            Some(row) => Some(WaitingCallback {
                run: row.try_get("run")?,
                started_by: UserId(row.try_get("started_by")?),
            }),
            None => None,
        })
    }

    /// Delivers Microsoft's answer, once: `true` when this call delivered it, `false` when the
    /// sign-in had an answer already, has expired or is gone.
    pub async fn deliver_signin_callback(
        &self,
        state_hash: &[u8; 32],
        delivered: &Delivered,
        now: OffsetDateTime,
    ) -> Result<bool, DbError> {
        let (code, error, codes) = match delivered {
            Delivered::Code(code) => (Some(code.as_str()), None, None),
            Delivered::Error { error, codes } => {
                (None, Some(error.as_str()), Some(Value::from(codes.clone())))
            }
        };
        let done = sqlx::query(
            "update graph_signin_callbacks \
             set code = $2, error = $3, error_codes = $4, arrived_at = $5 \
             where state_hash = $1 and arrived_at is null and expires_at > $5",
        )
        .bind(&state_hash[..])
        .bind(code)
        .bind(error)
        .bind(codes)
        .bind(now)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// Takes the answer delivered for the sign-in whose state hashes to `state_hash`, once,
    /// clearing the code in the same statement. `None` while nothing has arrived, after it was
    /// taken, or once expired.
    pub async fn take_signin_callback(
        &self,
        state_hash: &[u8; 32],
        now: OffsetDateTime,
    ) -> Result<Option<Delivered>, DbError> {
        let row = sqlx::query(
            "with old as ( \
                 select state_hash, code, error, error_codes from graph_signin_callbacks \
                 where state_hash = $1 and arrived_at is not null and taken_at is null \
                   and expires_at > $2 \
                 for update) \
             update graph_signin_callbacks t set taken_at = $2, code = null \
             from old where t.state_hash = old.state_hash \
             returning old.code, old.error, old.error_codes",
        )
        .bind(&state_hash[..])
        .bind(now)
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else { return Ok(None) };
        let code: Option<String> = row.try_get("code")?;
        let error: Option<String> = row.try_get("error")?;
        let codes: Option<Value> = row.try_get("error_codes")?;
        Ok(Some(match code {
            Some(code) => Delivered::Code(code),
            None => Delivered::Error {
                error: error.unwrap_or_default(),
                codes: codes
                    .as_ref()
                    .and_then(Value::as_array)
                    .map(|list| list.iter().filter_map(Value::as_u64).collect())
                    .unwrap_or_default(),
            },
        }))
    }

    /// Forgets the mailbox of `run`: it ended, or was cancelled.
    pub async fn forget_signin_callbacks(&self, run: Uuid) -> Result<(), DbError> {
        sqlx::query("delete from graph_signin_callbacks where run = $1")
            .bind(run)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Forgets every mailbox that expired before `now`; answers how many.
    pub async fn forget_expired_signin_callbacks(
        &self,
        now: OffsetDateTime,
    ) -> Result<u64, DbError> {
        let done = sqlx::query("delete from graph_signin_callbacks where expires_at <= $1")
            .bind(now)
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected())
    }
}
