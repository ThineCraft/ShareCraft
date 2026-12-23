//! Signing in with a work or school Microsoft account: the organisation's settings and the
//! sign-ins waiting for Microsoft to answer.

use collab_core::ids::UserId;
use serde_json::json;
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::events::{NewEvent, record};
use crate::{Db, DbError, SealedRow, SecretId};

/// The most sign-ins that wait at once; the one that expires soonest makes way.
const MAX_PENDING_SIGNINS: i64 = 1000;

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

/// A sign-in that has gone to Microsoft and not come back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingMicrosoftSignin {
    /// SHA-256 of the state.
    pub state_hash: [u8; 32],
    /// SHA-256 of the value in the browser's binding cookie.
    pub binding_hash: [u8; 32],
    /// The verifier and nonce, sealed.
    pub sealed: SealedRow,
    /// Where the person was going.
    pub next: String,
    /// Whether Microsoft was asked not to show anything.
    pub quiet: bool,
    pub expires_at: OffsetDateTime,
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
    /// the secret. The last outcome is kept as it is: `new`'s is not written. Answers the
    /// secret this one replaced, for the caller to forget. The caller checks that `actor` is
    /// an administrator.
    pub async fn put_microsoft_signin_settings(
        &self,
        actor: UserId,
        new: &MicrosoftSigninSettings,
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
        .bind(new.secret.map(|s| s.0))
        .bind(new.secret_expires)
        .bind(new.session_hours)
        .bind(actor.0)
        .execute(&mut *tx)
        .await?;
        let replaced = before.map(SecretId).filter(|old| new.secret != Some(*old));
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
                    "secret_changed": new.secret.map(|s| s.0) != before,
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

    /// Keeps a sign-in until Microsoft answers. Expired ones are dropped, and beyond 1,000
    /// those that expire soonest.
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
                 (select state_hash from microsoft_signins \
                  order by expires_at desc, state_hash offset $1)",
        )
        .bind(MAX_PENDING_SIGNINS - 1)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "insert into microsoft_signins \
                 (state_hash, binding_hash, key_id, seal_nonce, ciphertext, next, quiet, \
                  expires_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(pending.state_hash.as_slice())
        .bind(pending.binding_hash.as_slice())
        .bind(key_id)
        .bind(pending.sealed.nonce.as_slice())
        .bind(&pending.sealed.ciphertext)
        .bind(&pending.next)
        .bind(pending.quiet)
        .bind(pending.expires_at)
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
                       expires_at",
        )
        .bind(state_hash.as_slice())
        .fetch_optional(self.pool())
        .await?;
        let pending = row.as_ref().map(pending_from_row).transpose()?;
        Ok(pending.filter(|p| p.expires_at > now))
    }
}
