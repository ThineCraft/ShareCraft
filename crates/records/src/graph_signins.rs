//! The Microsoft sign-in runs that set up a SharePoint connection, give it access to a site or
//! renew its secret. A run is one row, and at most one run is `waiting` or `working` in the
//! whole of ShareCraft.
//!
//! The row holds ids and sentences only: no token, no device code, no user code and no secret
//! value. The administrator's tokens live in the memory of the front end that runs the run.

use collab_core::ids::UserId;
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::graph_sources::refused;
use crate::sources::SecretId;
use crate::{AccessError, Db, DbError};

/// What a run that stopped part way says. The saved ids make it resumable.
pub const STOPPED_PART_WAY: &str = "The sign-in stopped part way, perhaps because ShareCraft \
restarted. Choose Continue setup.";
/// What a grant or a renewal that stopped part way says: only a setup can be continued.
pub const STOPPED_START_AGAIN: &str = "The sign-in stopped part way, perhaps because ShareCraft \
restarted. Start again.";
/// A run still `waiting` or `working` that has recorded nothing for this long has stopped.
pub const RUN_STALE_AFTER_MINUTES: i64 = 30;
/// Finished runs are kept this long, for the page's last result.
pub const RUN_KEEP_DAYS: i64 = 30;

/// What a sign-in run is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigninPurpose {
    /// Make the app, its permission and its secret, and save the connection.
    Setup,
    /// Grant the app access to one site, then approve its library.
    Grant,
    /// Make a new client secret and remove the old one.
    Renew,
}

impl SigninPurpose {
    /// The word for it, as stored.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SigninPurpose::Setup => "setup",
            SigninPurpose::Grant => "grant",
            SigninPurpose::Renew => "renew",
        }
    }

    /// The purpose named `word`.
    #[must_use]
    pub fn parse(word: &str) -> Option<SigninPurpose> {
        match word {
            "setup" => Some(SigninPurpose::Setup),
            "grant" => Some(SigninPurpose::Grant),
            "renew" => Some(SigninPurpose::Renew),
            _ => None,
        }
    }
}

/// Where a run stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigninState {
    /// Waiting for the administrator to enter the code.
    Waiting,
    /// Signed in; the steps are running.
    Working,
    Done,
    Failed,
    Cancelled,
    /// The code ran out before it was entered.
    Expired,
}

impl SigninState {
    /// The word for it, as stored.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SigninState::Waiting => "waiting",
            SigninState::Working => "working",
            SigninState::Done => "done",
            SigninState::Failed => "failed",
            SigninState::Cancelled => "cancelled",
            SigninState::Expired => "expired",
        }
    }

    /// The state named `word`.
    #[must_use]
    pub fn parse(word: &str) -> Option<SigninState> {
        match word {
            "waiting" => Some(SigninState::Waiting),
            "working" => Some(SigninState::Working),
            "done" => Some(SigninState::Done),
            "failed" => Some(SigninState::Failed),
            "cancelled" => Some(SigninState::Cancelled),
            "expired" => Some(SigninState::Expired),
            _ => None,
        }
    }

    /// Whether the run is still going (`waiting` or `working`).
    #[must_use]
    pub fn is_active(self) -> bool {
        matches!(self, SigninState::Waiting | SigninState::Working)
    }
}

/// How a run that is done ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigninOutcome {
    /// Everything the run was for is in place.
    Complete,
    /// Done, but something is left for the administrator to do.
    Partial,
}

impl SigninOutcome {
    /// The word for it, as stored and answered.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SigninOutcome::Complete => "complete",
            SigninOutcome::Partial => "partial",
        }
    }

    /// The outcome named `word`.
    #[must_use]
    pub fn parse(word: &str) -> Option<SigninOutcome> {
        match word {
            "complete" => Some(SigninOutcome::Complete),
            "partial" => Some(SigninOutcome::Partial),
            _ => None,
        }
    }
}

/// A client secret a run made that no connection holds and nothing will remove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StraySecret {
    pub run: Uuid,
    pub started_by: UserId,
    pub purpose: SigninPurpose,
    /// The run's connection name.
    pub name: String,
    /// The sealed secret.
    pub secret: SecretId,
    /// The secret's id in Microsoft, so that it can be named.
    pub key_id: Option<String>,
}

/// A run to begin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewSigninRun {
    pub id: Uuid,
    pub purpose: SigninPurpose,
    pub started_by: UserId,
    /// The SharePoint host, such as `contoso.sharepoint.com`.
    pub host: String,
    /// The connection (`graph_tenants` id) made or used.
    pub connection: Uuid,
    /// The connection's name.
    pub name: String,
    /// A library to approve in the same run, as the administrator typed it.
    pub library_address: Option<String>,
    /// A failed run this one resumes: the ids it made are copied.
    pub continued_from: Option<Uuid>,
    /// What the run gives the app on the site: `"read"` or `"write"`.
    pub site_role: String,
}

/// One sign-in run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigninRun {
    pub id: Uuid,
    pub purpose: SigninPurpose,
    pub started_by: UserId,
    pub started_at: OffsetDateTime,
    pub host: String,
    pub connection: Uuid,
    pub name: String,
    pub library_address: Option<String>,
    pub state: SigninState,
    /// The step reached, for the page and for resuming.
    pub step: Option<String>,
    pub message: Option<String>,
    /// The reason word of a run that did not finish well.
    pub reason: Option<String>,
    /// The Microsoft account name the administrator signed in as.
    pub signed_in_as: Option<String>,
    pub app_object_id: Option<String>,
    pub app_id: Option<String>,
    pub app_sp_id: Option<String>,
    pub role_assignment_id: Option<String>,
    /// The id of the client secret this run made (an id, never the secret).
    pub new_key_id: Option<String>,
    /// The sealed client secret this run made.
    pub new_secret: Option<SecretId>,
    pub finished_at: Option<OffsetDateTime>,
    /// When the run last recorded a step, an id or a wait try. Staleness counts from here.
    pub last_step_at: OffsetDateTime,
    /// Whether the run approved a library.
    pub library_approved: bool,
    /// How a run that is done ended.
    pub outcome: Option<SigninOutcome>,
    /// What the run gives the app on the site: `"read"` or `"write"`.
    pub site_role: String,
}

/// What a run learned, to record. `None` leaves a column as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SigninIds {
    pub signed_in_as: Option<String>,
    pub app_object_id: Option<String>,
    pub app_id: Option<String>,
    pub app_sp_id: Option<String>,
    pub role_assignment_id: Option<String>,
    pub new_key_id: Option<String>,
    pub new_secret: Option<SecretId>,
}

/// The ids a continued run copies: object id, app id, service principal id, role assignment id.
type CarriedIds = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

const RUN_COLUMNS: &str = "id, purpose, started_by, started_at, host, connection, name, \
     library_address, state, step, message, reason, signed_in_as, app_object_id, app_id, \
     app_sp_id, role_assignment_id, new_key_id, new_secret, finished_at, last_step_at, \
     library_approved, outcome, site_role";

fn run_from_row(row: &PgRow) -> Result<SigninRun, sqlx::Error> {
    let purpose: String = row.try_get("purpose")?;
    let state: String = row.try_get("state")?;
    let outcome: Option<String> = row.try_get("outcome")?;
    let new_secret: Option<Uuid> = row.try_get("new_secret")?;
    Ok(SigninRun {
        id: row.try_get("id")?,
        purpose: SigninPurpose::parse(&purpose)
            .ok_or_else(|| sqlx::Error::Decode(format!("unknown purpose {purpose:?}").into()))?,
        started_by: UserId(row.try_get("started_by")?),
        started_at: row.try_get("started_at")?,
        host: row.try_get("host")?,
        connection: row.try_get("connection")?,
        name: row.try_get("name")?,
        library_address: row.try_get("library_address")?,
        state: SigninState::parse(&state)
            .ok_or_else(|| sqlx::Error::Decode(format!("unknown state {state:?}").into()))?,
        step: row.try_get("step")?,
        message: row.try_get("message")?,
        reason: row.try_get("reason")?,
        signed_in_as: row.try_get("signed_in_as")?,
        app_object_id: row.try_get("app_object_id")?,
        app_id: row.try_get("app_id")?,
        app_sp_id: row.try_get("app_sp_id")?,
        role_assignment_id: row.try_get("role_assignment_id")?,
        new_key_id: row.try_get("new_key_id")?,
        new_secret: new_secret.map(SecretId),
        finished_at: row.try_get("finished_at")?,
        last_step_at: row.try_get("last_step_at")?,
        library_approved: row.try_get("library_approved")?,
        outcome: outcome.as_deref().and_then(SigninOutcome::parse),
        site_role: row.try_get("site_role")?,
    })
}

impl Db {
    /// Begins the run `run`, in state `waiting`. In one transaction, runs still active that
    /// recorded nothing since `stale_before` become `failed` (reason `stopped`, message
    /// [`STOPPED_PART_WAY`], or [`STOPPED_START_AGAIN`] for a grant or a renewal) so a run left
    /// behind by a restart never blocks a new one; then the run is inserted. With `continued_from`, the app ids of that run are copied. `Exists`
    /// when another run is active, `NotFound` when `continued_from` is not a run or the
    /// administrator is unknown, `InvalidSetting` for a value the table refuses.
    pub async fn begin_signin_run(
        &self,
        run: &NewSigninRun,
        stale_before: OffsetDateTime,
    ) -> Result<(), AccessError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "update graph_signin_runs \
             set state = 'failed', reason = 'stopped', finished_at = now(), \
                 message = case when purpose = 'setup' then $2 else $3 end \
             where state in ('waiting', 'working') and last_step_at < $1",
        )
        .bind(stale_before)
        .bind(STOPPED_PART_WAY)
        .bind(STOPPED_START_AGAIN)
        .execute(&mut *tx)
        .await?;
        let carried: Option<CarriedIds> = match run.continued_from {
            None => None,
            Some(from) => {
                let row = sqlx::query_as(
                    "select app_object_id, app_id, app_sp_id, role_assignment_id \
                         from graph_signin_runs where id = $1",
                )
                .bind(from)
                .fetch_optional(&mut *tx)
                .await?;
                if row.is_none() {
                    return Err(AccessError::NotFound);
                }
                row
            }
        };
        let (object, app, sp, role) = carried.unwrap_or_default();
        sqlx::query(
            "insert into graph_signin_runs \
                 (id, purpose, started_by, host, connection, name, library_address, state, \
                  app_object_id, app_id, app_sp_id, role_assignment_id, site_role) \
             values ($1, $2, $3, $4, $5, $6, $7, 'waiting', $8, $9, $10, $11, $12)",
        )
        .bind(run.id)
        .bind(run.purpose.as_str())
        .bind(run.started_by.0)
        .bind(&run.host)
        .bind(run.connection)
        .bind(&run.name)
        .bind(&run.library_address)
        .bind(object)
        .bind(app)
        .bind(sp)
        .bind(role)
        .bind(&run.site_role)
        .execute(&mut *tx)
        .await
        .map_err(refused)?;
        tx.commit().await?;
        Ok(())
    }

    /// The run `id`, if there is one.
    pub async fn signin_run(&self, id: Uuid) -> Result<Option<SigninRun>, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {RUN_COLUMNS} from graph_signin_runs where id = $1"
        )))
        .bind(id)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(run_from_row).transpose()?)
    }

    /// The run that is `waiting` or `working`, if there is one.
    pub async fn active_signin_run(&self) -> Result<Option<SigninRun>, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {RUN_COLUMNS} from graph_signin_runs where state in ('waiting', 'working')"
        )))
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(run_from_row).transpose()?)
    }

    /// The newest run that has finished, in any way.
    pub async fn last_signin_run(&self) -> Result<Option<SigninRun>, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {RUN_COLUMNS} from graph_signin_runs \
             where state not in ('waiting', 'working') \
             order by coalesce(finished_at, started_at) desc, started_at desc limit 1"
        )))
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(run_from_row).transpose()?)
    }

    /// Moves the run `id` to `state` and `step`, with the sentence the page shows. `false`
    /// when the run is no longer active (cancelled, say), and nothing is written.
    pub async fn set_signin_step(
        &self,
        id: Uuid,
        state: SigninState,
        step: &str,
        message: Option<&str>,
    ) -> Result<bool, DbError> {
        let done = sqlx::query(
            "update graph_signin_runs set state = $2, step = $3, message = $4, \
                 last_step_at = now() \
             where id = $1 and state in ('waiting', 'working')",
        )
        .bind(id)
        .bind(state.as_str())
        .bind(step)
        .bind(message)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Records what the run learned. A `None` leaves its column as it is.
    pub async fn set_signin_ids(&self, id: Uuid, ids: &SigninIds) -> Result<(), DbError> {
        sqlx::query(
            "update graph_signin_runs set \
                 signed_in_as = coalesce($2, signed_in_as), \
                 app_object_id = coalesce($3, app_object_id), \
                 app_id = coalesce($4, app_id), \
                 app_sp_id = coalesce($5, app_sp_id), \
                 role_assignment_id = coalesce($6, role_assignment_id), \
                 new_key_id = coalesce($7, new_key_id), \
                 new_secret = coalesce($8, new_secret), \
                 last_step_at = now() \
             where id = $1",
        )
        .bind(id)
        .bind(&ids.signed_in_as)
        .bind(&ids.app_object_id)
        .bind(&ids.app_id)
        .bind(&ids.app_sp_id)
        .bind(&ids.role_assignment_id)
        .bind(&ids.new_key_id)
        .bind(ids.new_secret.map(|s| s.0))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Ends the run `id` in `state` (done, failed or expired), with its reason word and the
    /// sentence the page shows. `false` when the run is no longer active.
    pub async fn finish_signin_run(
        &self,
        id: Uuid,
        state: SigninState,
        reason: Option<&str>,
        message: &str,
    ) -> Result<bool, DbError> {
        self.finish_signin_run_with(id, state, reason, message, false, None)
            .await
    }

    /// As [`Db::finish_signin_run`], also recording whether the run approved a library and, for
    /// a run that is done, how it ended.
    pub async fn finish_signin_run_with(
        &self,
        id: Uuid,
        state: SigninState,
        reason: Option<&str>,
        message: &str,
        library_approved: bool,
        outcome: Option<SigninOutcome>,
    ) -> Result<bool, DbError> {
        let done = sqlx::query(
            "update graph_signin_runs \
             set state = $2, reason = $3, message = $4, finished_at = now(), \
                 library_approved = $5, outcome = $6 \
             where id = $1 and state in ('waiting', 'working')",
        )
        .bind(id)
        .bind(state.as_str())
        .bind(reason)
        .bind(message)
        .bind(library_approved)
        .bind(outcome.map(SigninOutcome::as_str))
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The client secrets that runs made and nothing holds: runs that failed or expired, runs
    /// cancelled or active that recorded nothing since `quiet_since`, whose sealed new secret no
    /// connection points at and which has not been forgotten. The caller forgets each and says
    /// so.
    pub async fn stray_signin_secrets(
        &self,
        quiet_since: OffsetDateTime,
    ) -> Result<Vec<StraySecret>, DbError> {
        let rows = sqlx::query(
            "select r.id, r.started_by, r.purpose, r.name, r.new_secret, r.new_key_id \
             from graph_signin_runs r \
             join secrets s on s.id = r.new_secret and s.forgotten_at is null \
             where not exists (select 1 from graph_tenants t where t.secret = r.new_secret) \
               and (r.state in ('failed', 'expired') \
                    or (r.state = 'cancelled' and r.finished_at < $1) \
                    or (r.state in ('waiting', 'working') and r.last_step_at < $1)) \
             order by r.started_at, r.id",
        )
        .bind(quiet_since)
        .fetch_all(self.pool())
        .await?;
        let mut strays = Vec::with_capacity(rows.len());
        for row in &rows {
            let purpose: String = row.try_get("purpose")?;
            let secret: Uuid = row.try_get("new_secret")?;
            strays.push(StraySecret {
                run: row.try_get("id")?,
                started_by: UserId(row.try_get("started_by")?),
                purpose: SigninPurpose::parse(&purpose).ok_or_else(|| {
                    sqlx::Error::Decode(format!("unknown purpose {purpose:?}").into())
                })?,
                name: row.try_get("name")?,
                secret: SecretId(secret),
                key_id: row.try_get("new_key_id")?,
            });
        }
        Ok(strays)
    }

    /// Cancels the run `id`. `true` if it was active; a run that is finished or not there
    /// answers `false`. Works on a run whose task is gone.
    pub async fn cancel_signin_run(&self, id: Uuid) -> Result<bool, DbError> {
        let done = sqlx::query(
            "update graph_signin_runs set state = 'cancelled', finished_at = now() \
             where id = $1 and state in ('waiting', 'working')",
        )
        .bind(id)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Deletes the finished runs that ended before `before`. Active runs stay. Answers how
    /// many went.
    pub async fn forget_signin_runs_before(&self, before: OffsetDateTime) -> Result<u64, DbError> {
        let done = sqlx::query(
            "delete from graph_signin_runs \
             where state not in ('waiting', 'working') \
               and coalesce(finished_at, started_at) < $1",
        )
        .bind(before)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected())
    }
}
