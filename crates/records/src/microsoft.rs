//! Signing in with a work or school Microsoft account: the organisation's settings, the
//! sign-ins waiting for Microsoft to answer, and the link from a Microsoft identity to an
//! account.

use std::collections::HashMap;

use collab_core::ids::{SessionId, UserId};
use serde_json::{Value, json};
use sqlx::postgres::{PgQueryResult, PgRow};
use sqlx::{PgConnection, Row};
use time::{Date, Duration, OffsetDateTime};
use uuid::Uuid;

use crate::accounts::{
    MAX_NAME_CHARS, UNIQUE_VIOLATION, require_admin, start_session_on, validate_email,
};
use crate::events::{NewEvent, record};
use crate::{AccountError, Db, DbError, SealedRow, SecretId, Session, SessionToken, SignInMethod};

/// The most sign-ins that wait at once; the one that expires soonest makes way.
const MAX_PENDING_SIGNINS: i64 = 1000;
/// The most sign-ins that wait at once for one client address.
const MAX_PENDING_PER_ADDRESS: i64 = 20;
/// The name of an account for which neither Microsoft's name nor the email gives one.
const FALLBACK_NAME: &str = "Microsoft user";

/// How Microsoft sign-in is set up. There is at most one of these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicrosoftSigninSettings {
    pub enabled: bool,
    pub tenant_id: Uuid,
    pub client_id: Uuid,
    /// The client secret, by its id in the secret store.
    pub secret: Option<SecretId>,
    /// The day the secret expires, as the administrator entered it.
    pub secret_expires: Option<Date>,
    /// How long a Microsoft session lasts, 1 to 720.
    pub session_hours: i32,
    /// `ok` or a reason code, from the last sign-in that came back. Written only by
    /// [`Db::note_microsoft_outcome`].
    pub last_outcome: Option<String>,
    pub last_outcome_at: Option<OffsetDateTime>,
}

/// What a save does with the client secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretChange {
    /// The one saved when this save is written, if any.
    Keep,
    Set(SecretId),
    Clear,
}

/// What [`Db::put_microsoft_signin_settings`] saves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicrosoftSigninChange {
    pub enabled: bool,
    pub tenant_id: Uuid,
    pub client_id: Uuid,
    pub secret: SecretChange,
    pub secret_expires: Option<Date>,
    pub session_hours: i32,
}

/// A sign-in that has gone to Microsoft and not come back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingMicrosoftSignin {
    /// SHA-256 of the state.
    pub state_hash: [u8; 32],
    /// SHA-256 of the value in the browser's binding cookie.
    pub binding_hash: [u8; 32],
    /// The client address that started it, as the sign-in throttle counts addresses.
    pub address: String,
    /// The verifier and nonce, sealed.
    pub sealed: SealedRow,
    /// Where the person was going.
    pub next: String,
    /// Whether Microsoft was asked not to show anything.
    pub quiet: bool,
    pub expires_at: OffsetDateTime,
}

/// Who Microsoft says has signed in, from a checked ID token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntraIdentity {
    pub tenant_id: Uuid,
    /// The person's permanent id in that organisation.
    pub object_id: Uuid,
    pub email: String,
    pub name: String,
}

/// How [`Db::sign_in_microsoft`] came by the account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountOutcome {
    /// It was already linked.
    Existing,
    /// It was made by this sign-in.
    Created,
    /// An administrator had marked it, and this sign-in linked it.
    Linked,
}

impl AccountOutcome {
    /// The value in the detail of `sign_in.microsoft`.
    fn as_str(self) -> &'static str {
        match self {
            AccountOutcome::Existing => "existing",
            AccountOutcome::Created => "created",
            AccountOutcome::Linked => "linked",
        }
    }
}

/// Why a Microsoft sign-in got no session.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MicrosoftSignInError {
    /// An account that is not marked for linking has the email.
    #[error("an account with this email already exists")]
    AccountExists,
    #[error("that account is turned off")]
    Disabled,
    #[error("that is not a valid email address")]
    InvalidEmail,
    #[error(transparent)]
    Db(#[from] DbError),
}

impl From<sqlx::Error> for MicrosoftSignInError {
    fn from(e: sqlx::Error) -> Self {
        MicrosoftSignInError::Db(e.into())
    }
}

/// How an account stands with Microsoft sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicrosoftLink {
    Linked,
    /// Not linked, and marked to be linked at the next Microsoft sign-in with its email.
    ConnectNext,
}

/// Whether a write went in. `false` if it clashed with a unique key, which means a sign-in
/// running at the same time got there first.
fn went_in(written: Result<PgQueryResult, sqlx::Error>) -> Result<bool, sqlx::Error> {
    match written {
        Ok(_) => Ok(true),
        Err(e)
            if e.as_database_error()
                .and_then(|d| d.code())
                .is_some_and(|code| code == UNIQUE_VIOLATION) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// `name` as an account may hold it: without control characters, `<` and `>`, and at most 60
/// characters. `None` if that leaves no letter or digit.
fn usable_name(name: &str) -> Option<String> {
    let kept: String = name
        .chars()
        .filter(|c| !c.is_control() && *c != '<' && *c != '>')
        .collect();
    let cut: String = kept.trim().chars().take(MAX_NAME_CHARS).collect();
    let cut = cut.trim_end();
    cut.chars()
        .any(char::is_alphanumeric)
        .then(|| cut.to_owned())
}

async fn account_event(
    conn: &mut PgConnection,
    kind: &'static str,
    actor: Option<UserId>,
    user: UserId,
    detail: Value,
) -> Result<(), sqlx::Error> {
    record(
        conn,
        NewEvent {
            kind,
            actor,
            subject: Some(user),
            document: None,
            node: None,
            detail,
        },
    )
    .await
}

/// Writes down that `who` is `user`. `false` as for [`went_in`].
async fn insert_link(
    conn: &mut PgConnection,
    user: UserId,
    who: &EntraIdentity,
) -> Result<bool, sqlx::Error> {
    let written = sqlx::query(
        "insert into entra_links (user_id, tenant_id, object_id, last_sign_in_at) \
         values ($1, $2, $3, now())",
    )
    .bind(user.0)
    .bind(who.tenant_id)
    .bind(who.object_id)
    .execute(conn)
    .await;
    went_in(written)
}

/// Brings a linked account's name and email up to what Microsoft says now. An email another
/// account has, or that is not one, is left as it was. `false` as for [`went_in`].
async fn follow_details(
    conn: &mut PgConnection,
    user: UserId,
    who: &EntraIdentity,
) -> Result<bool, sqlx::Error> {
    let (name, email): (String, String) =
        sqlx::query_as("select name, email from users where id = $1")
            .bind(user.0)
            .fetch_one(&mut *conn)
            .await?;
    let new_name = usable_name(&who.name).filter(|new| *new != name);
    let mut new_email = validate_email(&who.email).ok().filter(|new| *new != email);
    let mut email_kept = false;
    if let Some(wanted) = new_email {
        email_kept = sqlx::query_scalar(
            "select exists(select 1 from users where lower(email) = lower($1) and id <> $2)",
        )
        .bind(wanted)
        .bind(user.0)
        .fetch_one(&mut *conn)
        .await?;
        if email_kept {
            new_email = None;
        }
    }
    let mut changed = Vec::new();
    if new_name.is_some() {
        changed.push("name");
    }
    if new_email.is_some() {
        changed.push("email");
    }
    if changed.is_empty() && !email_kept {
        return Ok(true);
    }
    if !changed.is_empty() {
        let written = sqlx::query("update users set name = $2, email = $3 where id = $1")
            .bind(user.0)
            .bind(new_name.as_deref().unwrap_or(&name))
            .bind(new_email.unwrap_or(&email))
            .execute(&mut *conn)
            .await;
        if !went_in(written)? {
            return Ok(false);
        }
    }
    let mut detail = serde_json::Map::new();
    if !changed.is_empty() {
        detail.insert("changed".to_owned(), json!(changed));
    }
    if email_kept {
        detail.insert("email_kept".to_owned(), json!(true));
    }
    account_event(
        conn,
        "account.microsoft_details_changed",
        Some(user),
        user,
        Value::Object(detail),
    )
    .await?;
    Ok(true)
}

/// The account of `who`, found, linked or made on `conn`. `None` if a sign-in running at the
/// same time changed what this one saw: roll back and look again.
async fn microsoft_account(
    conn: &mut PgConnection,
    who: &EntraIdentity,
) -> Result<Option<(UserId, AccountOutcome)>, MicrosoftSignInError> {
    let linked: Option<Uuid> = sqlx::query_scalar(
        "select user_id from entra_links where tenant_id = $1 and object_id = $2",
    )
    .bind(who.tenant_id)
    .bind(who.object_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(user) = linked.map(UserId) {
        // The account before the link, as removing a link locks them.
        let disabled: Option<bool> = sqlx::query_scalar(
            "select disabled_at is not null from users where id = $1 for no key update",
        )
        .bind(user.0)
        .fetch_optional(&mut *conn)
        .await?;
        // Deleted since the link was read.
        let Some(disabled) = disabled else {
            return Ok(None);
        };
        let still = sqlx::query(
            "update entra_links set last_sign_in_at = now() \
             where user_id = $1 and tenant_id = $2 and object_id = $3",
        )
        .bind(user.0)
        .bind(who.tenant_id)
        .bind(who.object_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if still == 0 {
            return Ok(None);
        }
        if disabled {
            return Err(MicrosoftSignInError::Disabled);
        }
        if !follow_details(conn, user, who).await? {
            return Ok(None);
        }
        return Ok(Some((user, AccountOutcome::Existing)));
    }

    // Every stored address passed this check, so one that fails it is nobody's.
    let Ok(email) = validate_email(&who.email) else {
        return Err(MicrosoftSignInError::InvalidEmail);
    };
    let same_email: Option<(Uuid, bool, bool)> = sqlx::query_as(
        "select id, microsoft_connect_next, disabled_at is not null from users \
         where lower(email) = lower($1) for no key update",
    )
    .bind(email)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((id, marked, disabled)) = same_email {
        let user = UserId(id);
        // A new statement, so it sees what was committed while the lock above was waited for.
        let (has_link, is_ours): (bool, bool) = sqlx::query_as(
            "select exists(select 1 from entra_links where user_id = $1), \
                    exists(select 1 from entra_links where tenant_id = $2 and object_id = $3)",
        )
        .bind(user.0)
        .bind(who.tenant_id)
        .bind(who.object_id)
        .fetch_one(&mut *conn)
        .await?;
        if is_ours {
            return Ok(None);
        }
        if !marked || has_link {
            return Err(MicrosoftSignInError::AccountExists);
        }
        if disabled {
            return Err(MicrosoftSignInError::Disabled);
        }
        if !insert_link(conn, user, who).await? {
            return Ok(None);
        }
        sqlx::query("update users set microsoft_connect_next = false where id = $1")
            .bind(user.0)
            .execute(&mut *conn)
            .await?;
        account_event(
            conn,
            "account.microsoft_linked",
            Some(user),
            user,
            json!({ "by": "connect_next" }),
        )
        .await?;
        if !follow_details(conn, user, who).await? {
            return Ok(None);
        }
        return Ok(Some((user, AccountOutcome::Linked)));
    }

    let user = UserId(Uuid::new_v4());
    let name = usable_name(&who.name)
        .or_else(|| usable_name(email))
        .unwrap_or_else(|| FALLBACK_NAME.to_owned());
    let written = sqlx::query(
        "insert into users (id, email, name, password_hash, is_admin) \
         values ($1, $2, $3, null, false)",
    )
    .bind(user.0)
    .bind(email)
    .bind(name)
    .execute(&mut *conn)
    .await;
    if !went_in(written)? {
        return Ok(None);
    }
    account_event(
        conn,
        "user.created",
        None,
        user,
        json!({ "is_admin": false, "via": "microsoft" }),
    )
    .await?;
    if !insert_link(conn, user, who).await? {
        return Ok(None);
    }
    Ok(Some((user, AccountOutcome::Created)))
}

fn settings_from_row(row: &PgRow) -> Result<MicrosoftSigninSettings, sqlx::Error> {
    Ok(MicrosoftSigninSettings {
        enabled: row.try_get("enabled")?,
        tenant_id: row.try_get("tenant_id")?,
        client_id: row.try_get("client_id")?,
        secret: row.try_get::<Option<Uuid>, _>("secret")?.map(SecretId),
        secret_expires: row.try_get("secret_expires")?,
        session_hours: row.try_get("session_hours")?,
        last_outcome: row.try_get("last_outcome")?,
        last_outcome_at: row.try_get("last_outcome_at")?,
    })
}

fn pending_from_row(row: &PgRow) -> Result<PendingMicrosoftSignin, sqlx::Error> {
    let bytes = |column: &str| row.try_get::<Vec<u8>, _>(column);
    let wrong_length = || sqlx::Error::Decode("a stored value of the wrong length".into());
    Ok(PendingMicrosoftSignin {
        state_hash: bytes("state_hash")?
            .try_into()
            .map_err(|_| wrong_length())?,
        binding_hash: bytes("binding_hash")?
            .try_into()
            .map_err(|_| wrong_length())?,
        address: row.try_get("address")?,
        sealed: SealedRow {
            key_id: u32::try_from(row.try_get::<i32, _>("key_id")?)
                .map_err(|e| sqlx::Error::Decode(e.into()))?,
            nonce: bytes("seal_nonce")?
                .try_into()
                .map_err(|_| wrong_length())?,
            ciphertext: bytes("ciphertext")?,
        },
        next: row.try_get("next")?,
        quiet: row.try_get("quiet")?,
        expires_at: row.try_get("expires_at")?,
    })
}

impl Db {
    /// How Microsoft sign-in is set up; `None` if it never was.
    pub async fn microsoft_signin_settings(
        &self,
    ) -> Result<Option<MicrosoftSigninSettings>, DbError> {
        let row = sqlx::query(
            "select enabled, tenant_id, client_id, secret, secret_expires, session_hours, \
                    last_outcome, last_outcome_at \
             from microsoft_signin_settings",
        )
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(settings_from_row).transpose()?)
    }

    /// Saves how Microsoft sign-in is set up and records `settings.microsoft_signin`, without
    /// the secret. The last outcome is kept as it is. Answers the secret this save replaced or
    /// cleared, for the caller to forget. The caller checks that `actor` is an administrator.
    pub async fn put_microsoft_signin_settings(
        &self,
        actor: UserId,
        new: &MicrosoftSigninChange,
    ) -> Result<Option<SecretId>, DbError> {
        let mut tx = self.pool().begin().await?;
        // One save at a time, so that each replaced secret is answered exactly once, even
        // while there is no row to lock yet.
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('microsoft-settings', 0))")
            .execute(&mut *tx)
            .await?;
        let before: Option<Uuid> =
            sqlx::query_scalar("select secret from microsoft_signin_settings")
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
        let secret = match new.secret {
            SecretChange::Keep => before,
            SecretChange::Set(id) => Some(id.0),
            SecretChange::Clear => None,
        };
        sqlx::query(
            "insert into microsoft_signin_settings \
                 (enabled, tenant_id, client_id, secret, secret_expires, session_hours, set_by) \
             values ($1, $2, $3, $4, $5, $6, $7) \
             on conflict (id) do update set \
                 enabled = excluded.enabled, tenant_id = excluded.tenant_id, \
                 client_id = excluded.client_id, secret = excluded.secret, \
                 secret_expires = excluded.secret_expires, \
                 session_hours = excluded.session_hours, set_by = excluded.set_by, \
                 updated_at = now()",
        )
        .bind(new.enabled)
        .bind(new.tenant_id)
        .bind(new.client_id)
        .bind(secret)
        .bind(new.secret_expires)
        .bind(new.session_hours)
        .bind(actor.0)
        .execute(&mut *tx)
        .await?;
        let replaced = before.filter(|old| secret != Some(*old)).map(SecretId);
        record(
            &mut tx,
            NewEvent {
                kind: "settings.microsoft_signin",
                actor: Some(actor),
                subject: None,
                document: None,
                node: None,
                detail: json!({
                    "enabled": new.enabled,
                    "tenant_id": new.tenant_id,
                    "client_id": new.client_id,
                    "session_hours": new.session_hours,
                    "secret_changed": secret != before,
                }),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(replaced)
    }

    /// Notes how the last sign-in that came back ended: `ok` or a reason code. Does nothing
    /// if Microsoft sign-in was never set up.
    pub async fn note_microsoft_outcome(&self, reason: &str) -> Result<(), DbError> {
        sqlx::query(
            "update microsoft_signin_settings set last_outcome = $1, last_outcome_at = now()",
        )
        .bind(reason)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Keeps a sign-in until Microsoft answers. Expired ones are dropped; beyond 20 for its
    /// address, that address's own that expire soonest; and beyond 1,000 in all, those that
    /// expire soonest.
    pub async fn put_microsoft_signin(
        &self,
        pending: &PendingMicrosoftSignin,
    ) -> Result<(), DbError> {
        let key_id = i32::try_from(pending.sealed.key_id).map_err(DbError::new)?;
        let mut tx = self.pool().begin().await?;
        // One at a time, or two at once could both see room and pass the limit.
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('microsoft-signins', 0))")
            .execute(&mut *tx)
            .await?;
        sqlx::query("delete from microsoft_signins where expires_at <= now()")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "delete from microsoft_signins where state_hash in \
                 (select state_hash from microsoft_signins where address = $1 \
                  order by expires_at desc, state_hash offset $2)",
        )
        .bind(&pending.address)
        .bind(MAX_PENDING_PER_ADDRESS - 1)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "delete from microsoft_signins where state_hash in \
                 (select state_hash from microsoft_signins \
                  order by expires_at desc, state_hash offset $1)",
        )
        .bind(MAX_PENDING_SIGNINS - 1)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "insert into microsoft_signins \
                 (state_hash, binding_hash, key_id, seal_nonce, ciphertext, next, quiet, \
                  expires_at, address) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(pending.state_hash.as_slice())
        .bind(pending.binding_hash.as_slice())
        .bind(key_id)
        .bind(pending.sealed.nonce.as_slice())
        .bind(&pending.sealed.ciphertext)
        .bind(&pending.next)
        .bind(pending.quiet)
        .bind(pending.expires_at)
        .bind(&pending.address)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The waiting sign-in with this state, which is deleted: it can be taken once. `None` if
    /// there is none or it had expired at `now`.
    pub async fn take_microsoft_signin(
        &self,
        state_hash: &[u8; 32],
        now: OffsetDateTime,
    ) -> Result<Option<PendingMicrosoftSignin>, DbError> {
        let row = sqlx::query(
            "delete from microsoft_signins where state_hash = $1 \
             returning state_hash, binding_hash, key_id, seal_nonce, ciphertext, next, quiet, \
                       expires_at, address",
        )
        .bind(state_hash.as_slice())
        .fetch_optional(self.pool())
        .await?;
        let pending = row.as_ref().map(pending_from_row).transpose()?;
        Ok(pending.filter(|p| p.expires_at > now))
    }

    /// Signs in the person Microsoft vouches for, with a session lasting `lifetime`: the
    /// account linked to their identity; else the account with their email, if an
    /// administrator marked it; else, if no account has their email, a new one. Records
    /// `sign_in.microsoft`. All or nothing.
    pub async fn sign_in_microsoft(
        &self,
        who: &EntraIdentity,
        lifetime: Duration,
    ) -> Result<(Session, SessionToken, AccountOutcome), MicrosoftSignInError> {
        // Twice: the second look sees what a sign-in running at the same time left.
        for _ in 0..2 {
            let mut tx = self.pool().begin().await?;
            let Some((user, outcome)) = microsoft_account(&mut tx, who).await? else {
                tx.rollback().await?;
                continue;
            };
            let Some((session, token)) =
                start_session_on(&mut tx, user, lifetime, SignInMethod::Microsoft).await?
            else {
                return Err(MicrosoftSignInError::Disabled);
            };
            account_event(
                &mut tx,
                "sign_in.microsoft",
                Some(user),
                user,
                json!({ "account": outcome.as_str() }),
            )
            .await?;
            tx.commit().await?;
            return Ok((session, token, outcome));
        }
        Err(DbError::new("a Microsoft sign-in clashed with another twice").into())
    }

    /// Marks an account to be linked at the next Microsoft sign-in with its email, or takes
    /// the mark away, recorded as `account.microsoft_connect_next`. `actor` must be an
    /// enabled administrator. An account that is linked already cannot be marked
    /// ([`AccountError::MicrosoftLinked`]).
    pub async fn set_microsoft_connect_next(
        &self,
        actor: UserId,
        user: UserId,
        on: bool,
    ) -> Result<(), AccountError> {
        let mut tx = self.pool().begin().await?;
        require_admin(&mut tx, actor).await?;
        // The account before the link, as a sign-in locks them.
        let exists: Option<Uuid> =
            sqlx::query_scalar("select id from users where id = $1 for no key update")
                .bind(user.0)
                .fetch_optional(&mut *tx)
                .await?;
        if exists.is_none() {
            return Err(AccountError::NotFound);
        }
        if on {
            let linked: bool =
                sqlx::query_scalar("select exists (select 1 from entra_links where user_id = $1)")
                    .bind(user.0)
                    .fetch_one(&mut *tx)
                    .await?;
            if linked {
                return Err(AccountError::MicrosoftLinked);
            }
        }
        sqlx::query("update users set microsoft_connect_next = $2 where id = $1")
            .bind(user.0)
            .bind(on)
            .execute(&mut *tx)
            .await?;
        account_event(
            &mut tx,
            "account.microsoft_connect_next",
            Some(actor),
            user,
            json!({ "on": on }),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Unlinks an account from its Microsoft identity and ends the sessions that were signed in
    /// with Microsoft, recorded as `account.microsoft_unlinked`. Answers the sessions ended, for
    /// the caller to close what they have open; `None`, and nothing changes, if it had no link.
    /// `actor` must be an enabled administrator.
    pub async fn remove_microsoft_link(
        &self,
        actor: UserId,
        user: UserId,
    ) -> Result<Option<Vec<SessionId>>, AccountError> {
        let mut tx = self.pool().begin().await?;
        require_admin(&mut tx, actor).await?;
        // The account before the link, as a sign-in locks them.
        let exists: Option<Uuid> =
            sqlx::query_scalar("select id from users where id = $1 for no key update")
                .bind(user.0)
                .fetch_optional(&mut *tx)
                .await?;
        if exists.is_none() {
            return Err(AccountError::NotFound);
        }
        let removed = sqlx::query("delete from entra_links where user_id = $1")
            .bind(user.0)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if removed == 0 {
            return Ok(None);
        }
        // A mark left on it would link it again at the next sign-in.
        sqlx::query("update users set microsoft_connect_next = false where id = $1")
            .bind(user.0)
            .execute(&mut *tx)
            .await?;
        let ended: Vec<Uuid> = sqlx::query_scalar(
            "update sessions set ended_at = now() \
             where user_id = $1 and signed_in_with = 'microsoft' and ended_at is null \
             returning id",
        )
        .bind(user.0)
        .fetch_all(&mut *tx)
        .await?;
        account_event(
            &mut tx,
            "account.microsoft_unlinked",
            Some(actor),
            user,
            json!({ "sessions_ended": ended.len() }),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(ended.into_iter().map(SessionId).collect()))
    }

    /// The accounts that are linked, or marked to be, by account.
    pub async fn microsoft_links(&self) -> Result<HashMap<UserId, MicrosoftLink>, DbError> {
        let rows: Vec<(Uuid, bool)> = sqlx::query_as(
            "select u.id, l.user_id is not null from users u \
             left join entra_links l on l.user_id = u.id \
             where l.user_id is not null or u.microsoft_connect_next",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, linked)| {
                let link = if linked {
                    MicrosoftLink::Linked
                } else {
                    MicrosoftLink::ConnectNext
                };
                (UserId(id), link)
            })
            .collect())
    }
}
