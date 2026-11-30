//! One-time setup commands. An administrator makes a code; a PowerShell session that presents it
//! registers the ShareCraft Setup client in their Microsoft tenant and posts the ids back. Only
//! the SHA-256 hash of a code is stored. A code works once, and making a new one voids any unused
//! one. The saved client is the `graph_setup_client` row in `settings`.

use collab_core::ids::UserId;
use serde_json::Value;
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::{Db, DbError};

/// The `settings` key that holds the saved setup client.
const SETUP_CLIENT_KEY: &str = "graph_setup_client";

/// The ShareCraft Setup client an administrator registered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupClient {
    pub client_id: String,
    pub tenant_id: String,
    pub registered_at: OffsetDateTime,
    /// The sign-in callback addresses registered through setup commands, oldest first (D116).
    pub redirect_uris: Vec<String>,
}

/// Where a setup command stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandState {
    /// Made, not yet fetched.
    Waiting,
    /// The script was fetched; the ids have not come back.
    Fetched,
    /// Used: the client is saved.
    Done,
    /// Ran out (or was replaced) before it was used.
    Expired,
}

/// One setup command, without its code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupCommand {
    pub id: Uuid,
    /// The origin the served script calls back.
    pub origin: String,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub fetched_at: Option<OffsetDateTime>,
    pub used_at: Option<OffsetDateTime>,
    pub client_id: Option<String>,
    pub tenant_id: Option<String>,
}

impl SetupCommand {
    /// Where the command stands at `now`.
    #[must_use]
    pub fn state(&self, now: OffsetDateTime) -> CommandState {
        if self.used_at.is_some() {
            CommandState::Done
        } else if self.expires_at <= now {
            CommandState::Expired
        } else if self.fetched_at.is_some() {
            CommandState::Fetched
        } else {
            CommandState::Waiting
        }
    }
}

/// What using a code did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UseOutcome {
    /// The code was good; the client is saved.
    Saved(SetupClient),
    /// The code was used before.
    Used,
    /// No such live code (never made, expired or voided).
    Unknown,
}

const COMMAND_COLUMNS: &str =
    "id, origin, created_at, expires_at, fetched_at, used_at, client_id, tenant_id";

fn command_from_row(row: &PgRow) -> Result<SetupCommand, sqlx::Error> {
    Ok(SetupCommand {
        id: row.try_get("id")?,
        origin: row.try_get("origin")?,
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
        fetched_at: row.try_get("fetched_at")?,
        used_at: row.try_get("used_at")?,
        client_id: row.try_get("client_id")?,
        tenant_id: row.try_get("tenant_id")?,
    })
}

impl Db {
    /// Makes a setup command for the code whose SHA-256 hash is `code_hash`, valid for `ttl`
    /// from `now`. In one transaction, every unused command not yet voided is voided, so at most
    /// one is live.
    pub async fn make_setup_command(
        &self,
        code_hash: &[u8; 32],
        origin: &str,
        by: UserId,
        now: OffsetDateTime,
        ttl: Duration,
    ) -> Result<SetupCommand, DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "update graph_setup_commands set voided_at = $1 \
             where used_at is null and voided_at is null",
        )
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into graph_setup_commands \
                 (id, code_hash, origin, created_by, created_at, expires_at) \
             values ($1, $2, $3, $4, $5, $6) returning {COMMAND_COLUMNS}"
        )))
        .bind(Uuid::new_v4())
        .bind(&code_hash[..])
        .bind(origin)
        .bind(by.0)
        .bind(now)
        .bind(now + ttl)
        .fetch_one(&mut *tx)
        .await?;
        let command = command_from_row(&row)?;
        tx.commit().await?;
        Ok(command)
    }

    /// The command for `code_hash` if it is unused, not voided and not expired at `now`.
    pub async fn live_setup_command(
        &self,
        code_hash: &[u8; 32],
        now: OffsetDateTime,
    ) -> Result<Option<SetupCommand>, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {COMMAND_COLUMNS} from graph_setup_commands \
             where code_hash = $1 and used_at is null and voided_at is null and expires_at > $2"
        )))
        .bind(&code_hash[..])
        .bind(now)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(command_from_row).transpose()?)
    }

    /// Records that the script of command `id` was fetched. Only the first fetch is recorded;
    /// the code stays live.
    pub async fn mark_setup_command_fetched(
        &self,
        id: Uuid,
        now: OffsetDateTime,
    ) -> Result<(), DbError> {
        sqlx::query(
            "update graph_setup_commands set fetched_at = $2 where id = $1 and fetched_at is null",
        )
        .bind(id)
        .bind(now)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Uses the code: in one transaction, marks it used and saves the client as the
    /// `graph_setup_client` setting, changed by the administrator who made the code. Of two
    /// racing uses exactly one saves. `Used` when the code was used before, `Unknown` when no
    /// live code has this hash.
    ///
    /// `redirect_uri` is added to the saved client's `redirect_uris` when the client id is the
    /// one saved already (never replacing the list, so two addresses can both work); a different
    /// client id starts a list of its own, since the old addresses are on the old registration.
    pub async fn use_setup_command(
        &self,
        code_hash: &[u8; 32],
        client_id: &str,
        tenant_id: &str,
        redirect_uri: &str,
        now: OffsetDateTime,
    ) -> Result<UseOutcome, DbError> {
        let mut tx = self.pool().begin().await?;
        let made_by: Option<Uuid> = sqlx::query_scalar(
            "update graph_setup_commands \
             set used_at = $2, client_id = $3, tenant_id = $4 \
             where code_hash = $1 and used_at is null and voided_at is null and expires_at > $2 \
             returning created_by",
        )
        .bind(&code_hash[..])
        .bind(now)
        .bind(client_id)
        .bind(tenant_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(made_by) = made_by else {
            let used: bool = sqlx::query_scalar(
                "select exists (select 1 from graph_setup_commands \
                 where code_hash = $1 and used_at is not null)",
            )
            .bind(&code_hash[..])
            .fetch_one(&mut *tx)
            .await?;
            return Ok(if used {
                UseOutcome::Used
            } else {
                UseOutcome::Unknown
            });
        };
        let before: Option<Value> =
            sqlx::query_scalar("select value from settings where key = $1 for update")
                .bind(SETUP_CLIENT_KEY)
                .fetch_optional(&mut *tx)
                .await?;
        let mut redirect_uris = before
            .as_ref()
            .filter(|value| value.get("client_id").and_then(Value::as_str) == Some(client_id))
            .map(redirects_of)
            .unwrap_or_default();
        if !redirect_uris.iter().any(|known| known == redirect_uri) {
            redirect_uris.push(redirect_uri.to_owned());
        }
        sqlx::query(
            "insert into settings (key, value, changed_by, changed_at) \
             values ($1, jsonb_build_object('client_id', $2::text, 'tenant_id', $3::text, \
                     'registered_at', $4::timestamptz, 'redirect_uris', $6::jsonb), $5, $4) \
             on conflict (key) do update set value = excluded.value, \
                 changed_by = excluded.changed_by, changed_at = excluded.changed_at",
        )
        .bind(SETUP_CLIENT_KEY)
        .bind(client_id)
        .bind(tenant_id)
        .bind(now)
        .bind(made_by)
        .bind(Value::from(redirect_uris.clone()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(UseOutcome::Saved(SetupClient {
            client_id: client_id.to_owned(),
            tenant_id: tenant_id.to_owned(),
            registered_at: now,
            redirect_uris,
        }))
    }

    /// The newest command that has not been voided.
    pub async fn current_setup_command(&self) -> Result<Option<SetupCommand>, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {COMMAND_COLUMNS} from graph_setup_commands \
             where voided_at is null order by created_at desc, id limit 1"
        )))
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(command_from_row).transpose()?)
    }

    /// The setup client an administrator registered, if one is saved.
    pub async fn saved_setup_client(&self) -> Result<Option<SetupClient>, DbError> {
        let row = sqlx::query(
            "select value, (value->>'registered_at')::timestamptz as registered_at \
             from settings where key = $1",
        )
        .bind(SETUP_CLIENT_KEY)
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else { return Ok(None) };
        let value: Value = row.try_get("value")?;
        let text = |name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
        let registered_at: Option<OffsetDateTime> = row.try_get("registered_at")?;
        Ok(
            match (text("client_id"), text("tenant_id"), registered_at) {
                (Some(client_id), Some(tenant_id), Some(registered_at)) => Some(SetupClient {
                    client_id,
                    tenant_id,
                    registered_at,
                    redirect_uris: redirects_of(&value),
                }),
                _ => None,
            },
        )
    }
}

/// The `redirect_uris` strings of a saved setting; none when it has no list (saved before D116).
fn redirects_of(value: &Value) -> Vec<String> {
    value
        .get("redirect_uris")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
