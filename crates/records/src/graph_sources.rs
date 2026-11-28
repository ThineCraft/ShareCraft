//! SharePoint sources: the organisation's Microsoft 365 tenants, the document libraries an
//! administrator approved, and what a connected library keeps of its Graph walk (the delta
//! bookmark and the item table). The Graph calls themselves are the server's.
//!
//! A tenant's client secret is a [`SecretId`] only. Nothing in this crate opens it, and no
//! secret value, token or link a person could use is stored here: a delta link names a
//! position in a library's changes and is the one Graph URL kept.

use std::collections::HashMap;

use collab_core::ids::{NodeId, UserId};
use sqlx::postgres::PgRow;
use sqlx::{Postgres, QueryBuilder, Row};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::sources::{NewSource, SecretId};
use crate::{AccessError, Db, DbError};

/// The most Microsoft 365 tenants an organisation records.
pub const MAX_GRAPH_TENANTS: usize = 5;
/// The most SharePoint libraries an organisation approves.
pub const MAX_GRAPH_LIBRARIES: usize = 50;
/// The sentence a library shows when its approval is withdrawn.
pub const GRAPH_WITHDRAWN: &str = "This SharePoint library is no longer approved for ShareCraft.";

/// PostgreSQL's code for a row a unique index refuses.
const UNIQUE_VIOLATION: &str = "23505";
/// PostgreSQL's code for a row a check constraint refuses.
const CHECK_VIOLATION: &str = "23514";
/// PostgreSQL's code for a row that names a row which is not there.
const FOREIGN_KEY_VIOLATION: &str = "23503";
/// Rows per insert, to stay far below the parameter limit of one statement.
const ITEMS_PER_INSERT: usize = 1000;

/// A Microsoft 365 tenant ShareCraft may read as an application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphTenant {
    pub id: Uuid,
    /// What the administrator calls it.
    pub name: String,
    /// The SharePoint host, such as `contoso.sharepoint.com`.
    pub host: String,
    /// The directory (tenant) GUID.
    pub tenant_id: String,
    /// The application (client) GUID.
    pub client_id: String,
    /// The sealed client secret.
    pub secret: SecretId,
    /// When the client secret stops working, if the administrator said.
    pub secret_expires: Option<Date>,
    pub set_by: UserId,
    pub set_at: OffsetDateTime,
    /// How the connection was made.
    pub set_up_by: SetUpBy,
    /// The app's object id in Microsoft Entra, when ShareCraft made the app.
    pub app_object_id: Option<String>,
    /// The app's service principal id, when ShareCraft made the app.
    pub app_sp_id: Option<String>,
    /// The id of the client secret ShareCraft made (an id, never the secret).
    pub secret_key_id: Option<String>,
    /// Microsoft has not yet let the app sign in; the page offers "Check again".
    pub check_pending: bool,
}

/// How a connection was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetUpBy {
    /// By hand: the administrator typed the ids and the secret.
    Manual,
    /// By one administrator sign-in.
    Signin,
}

impl SetUpBy {
    /// The word for it, as stored.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SetUpBy::Manual => "manual",
            SetUpBy::Signin => "signin",
        }
    }

    /// The way named `word`.
    #[must_use]
    pub fn parse(word: &str) -> Option<SetUpBy> {
        match word {
            "manual" => Some(SetUpBy::Manual),
            "signin" => Some(SetUpBy::Signin),
            _ => None,
        }
    }
}

/// What a sign-in set-up made, kept with the connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupIds {
    pub app_object_id: String,
    pub app_sp_id: String,
    pub secret_key_id: String,
}

/// A tenant to record, or to change when `id` is recorded already.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewGraphTenant {
    pub id: Uuid,
    pub name: String,
    pub host: String,
    pub tenant_id: String,
    pub client_id: String,
    pub secret: SecretId,
    pub secret_expires: Option<Date>,
    pub set_by: UserId,
    /// `Some` when a sign-in made the app and the secret. `None` is a connection typed by
    /// hand; on a change it keeps what the row remembers of a sign-in.
    pub setup: Option<SetupIds>,
    /// Whether Microsoft has yet to let the app sign in.
    pub check_pending: bool,
}

/// What a secret renewal replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenewedSecret {
    pub old_secret: SecretId,
    pub old_key_id: Option<String>,
}

/// A document library an administrator approved for connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphLibrary {
    pub id: Uuid,
    pub tenant: Uuid,
    /// Graph's site id: `host,siteId,webId`.
    pub site_id: String,
    pub drive_id: String,
    pub name: String,
    pub web_url: String,
    pub approved_by: UserId,
    pub approved_at: OffsetDateTime,
}

/// A library to approve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewGraphLibrary {
    pub tenant: Uuid,
    pub site_id: String,
    pub drive_id: String,
    pub name: String,
    pub web_url: String,
    pub approved_by: UserId,
}

/// What a new SharePoint connection reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewGraphState {
    /// The approved library.
    pub approval: Uuid,
    /// A folder of it (its driveItem id); `None` for the whole library.
    pub folder_id: Option<String>,
    /// Show items that have SharePoint permissions of their own.
    pub show_restricted: bool,
}

/// A connected library's Graph state and delta bookmark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphState {
    pub library: NodeId,
    pub approval: Uuid,
    pub folder_id: Option<String>,
    pub show_restricted: bool,
    /// Where the next delta call starts, once a walk has finished.
    pub delta_link: Option<String>,
    /// Where a walk that is not finished resumes.
    pub cursor: Option<String>,
    /// A full walk is under way; whatever it does not see is deleted when it ends.
    pub resyncing: bool,
    /// Moves when a resync begins; a page carries the generation it was fetched under.
    pub generation: i64,
}

/// What a driveItem is, as far as ShareCraft shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphKind {
    File,
    Folder,
    /// A OneNote notebook or another package: hidden.
    Package,
}

impl GraphKind {
    /// The word for the kind, as stored.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            GraphKind::File => "file",
            GraphKind::Folder => "folder",
            GraphKind::Package => "package",
        }
    }

    /// The kind named `word`.
    #[must_use]
    pub fn parse(word: &str) -> Option<GraphKind> {
        match word {
            "file" => Some(GraphKind::File),
            "folder" => Some(GraphKind::Folder),
            "package" => Some(GraphKind::Package),
            _ => None,
        }
    }
}

/// One driveItem of a library, as the last walk saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphItem {
    /// The driveItem id: the item's identity.
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub kind: GraphKind,
    pub size: u64,
    pub etag: Option<String>,
    /// The base64 QuickXorHash of the content, when SharePoint gives one.
    pub quick_xor: Option<String>,
    pub mtime_ns: Option<i64>,
    /// The library's root (or the connected folder).
    pub is_root: bool,
    pub deleted: bool,
    /// The item has SharePoint permissions of its own.
    pub own_permissions: bool,
    /// SharePoint marked the item as malware.
    pub flagged: bool,
    pub checked_out_by: Option<String>,
    pub modified_by: Option<String>,
    /// The item's address in SharePoint (a page in the browser), when Graph gave one.
    pub web_url: Option<String>,
}

/// The change tag of a SharePoint file: `q{size}-{quickXorHash}`, or `m{size}-{mtime_ns}` when
/// SharePoint has no hash for it yet. Never the eTag (which changes on a rename) or the cTag.
#[must_use]
pub fn graph_tag(item: &GraphItem) -> String {
    match &item.quick_xor {
        Some(hash) => format!("q{}-{hash}", item.size),
        None => format!("m{}-{}", item.size, item.mtime_ns.unwrap_or(0)),
    }
}

/// What a SharePoint change tag says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphTag {
    /// The content's QuickXorHash.
    Quick(String),
    /// The modified time, in nanoseconds, of a file with no hash yet.
    Modified(i64),
}

/// Reads a SharePoint change tag (see [`graph_tag`]) for a file of `size` bytes; `None` when it
/// is not one.
#[must_use]
pub fn graph_tag_parts(tag: &str, size: u64) -> Option<GraphTag> {
    let size = size.to_string();
    if let Some(hash) = tag
        .strip_prefix('q')
        .and_then(|rest| rest.strip_prefix(size.as_str()))
        .and_then(|rest| rest.strip_prefix('-'))
    {
        return (!hash.is_empty()).then(|| GraphTag::Quick(hash.to_owned()));
    }
    tag.strip_prefix('m')
        .and_then(|rest| rest.strip_prefix(size.as_str()))
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|ns| ns.parse().ok())
        .map(GraphTag::Modified)
}

/// Maps a refused write to the answer for its constraint.
pub(crate) fn refused(error: sqlx::Error) -> AccessError {
    let code = match &error {
        sqlx::Error::Database(d) => d.code().map(std::borrow::Cow::into_owned),
        _ => None,
    };
    match code.as_deref() {
        Some(UNIQUE_VIOLATION) => AccessError::Exists,
        Some(CHECK_VIOLATION) => AccessError::InvalidSetting,
        Some(FOREIGN_KEY_VIOLATION) => AccessError::NotFound,
        _ => error.into(),
    }
}

fn tenant_from_row(row: &PgRow) -> Result<GraphTenant, sqlx::Error> {
    let set_up_by: String = row.try_get("set_up_by")?;
    Ok(GraphTenant {
        set_up_by: SetUpBy::parse(&set_up_by).ok_or_else(|| {
            sqlx::Error::Decode(format!("unknown set_up_by {set_up_by:?}").into())
        })?,
        app_object_id: row.try_get("app_object_id")?,
        app_sp_id: row.try_get("app_sp_id")?,
        secret_key_id: row.try_get("secret_key_id")?,
        check_pending: row.try_get("check_pending")?,
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        host: row.try_get("host")?,
        tenant_id: row.try_get("tenant_id")?,
        client_id: row.try_get("client_id")?,
        secret: SecretId(row.try_get("secret")?),
        secret_expires: row.try_get("secret_expires")?,
        set_by: UserId(row.try_get("set_by")?),
        set_at: row.try_get("set_at")?,
    })
}

fn library_from_row(row: &PgRow) -> Result<GraphLibrary, sqlx::Error> {
    Ok(GraphLibrary {
        id: row.try_get("id")?,
        tenant: row.try_get("tenant")?,
        site_id: row.try_get("site_id")?,
        drive_id: row.try_get("drive_id")?,
        name: row.try_get("name")?,
        web_url: row.try_get("web_url")?,
        approved_by: UserId(row.try_get("approved_by")?),
        approved_at: row.try_get("approved_at")?,
    })
}

fn item_from_row(row: &PgRow) -> Result<GraphItem, sqlx::Error> {
    let kind: String = row.try_get("kind")?;
    let size: i64 = row.try_get("size")?;
    Ok(GraphItem {
        id: row.try_get("id")?,
        parent_id: row.try_get("parent_id")?,
        name: row.try_get("name")?,
        kind: GraphKind::parse(&kind)
            .ok_or_else(|| sqlx::Error::Decode(format!("unknown item kind {kind:?}").into()))?,
        size: u64::try_from(size).map_err(|e| sqlx::Error::Decode(e.into()))?,
        etag: row.try_get("etag")?,
        quick_xor: row.try_get("quick_xor")?,
        mtime_ns: row.try_get("mtime_ns")?,
        is_root: row.try_get("is_root")?,
        deleted: row.try_get("deleted")?,
        own_permissions: row.try_get("own_permissions")?,
        flagged: row.try_get("flagged")?,
        checked_out_by: row.try_get("checked_out_by")?,
        modified_by: row.try_get("modified_by")?,
        web_url: row.try_get("web_url")?,
    })
}

const TENANT_COLUMNS: &str = "id, name, host, tenant_id, client_id, secret, secret_expires, \
     set_by, set_at, set_up_by, app_object_id, app_sp_id, secret_key_id, check_pending";
const LIBRARY_COLUMNS: &str =
    "id, tenant, site_id, drive_id, name, web_url, approved_by, approved_at";

impl Db {
    /// The recorded tenants, by name.
    pub async fn graph_tenants(&self) -> Result<Vec<GraphTenant>, DbError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {TENANT_COLUMNS} from graph_tenants order by name, id"
        )))
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(tenant_from_row)
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// The tenant `id`, if recorded.
    pub async fn graph_tenant(&self, id: Uuid) -> Result<Option<GraphTenant>, DbError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {TENANT_COLUMNS} from graph_tenants where id = $1"
        )))
        .bind(id)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(tenant_from_row).transpose()?)
    }

    /// Records the tenant `t`, or changes it when its id is recorded already. Answers the
    /// secret the change replaced, which the caller forgets; `None` for a new tenant or a
    /// secret that stayed. `TooMany` beyond [`MAX_GRAPH_TENANTS`], `Exists` when another
    /// tenant has the host, `InvalidSetting` for a value the table refuses.
    pub async fn put_graph_tenant(
        &self,
        t: &NewGraphTenant,
    ) -> Result<Option<SecretId>, AccessError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('graph-tenants', 0))")
            .execute(&mut *tx)
            .await?;
        let old: Option<Uuid> =
            sqlx::query_scalar("select secret from graph_tenants where id = $1 for update")
                .bind(t.id)
                .fetch_optional(&mut *tx)
                .await?;
        let replaced = match old {
            None => {
                let count: i64 = sqlx::query_scalar("select count(*) from graph_tenants")
                    .fetch_one(&mut *tx)
                    .await?;
                if usize::try_from(count).is_ok_and(|count| count >= MAX_GRAPH_TENANTS) {
                    return Err(AccessError::TooMany(MAX_GRAPH_TENANTS));
                }
                sqlx::query(
                    "insert into graph_tenants \
                         (id, name, host, tenant_id, client_id, secret, secret_expires, set_by, \
                          set_up_by, app_object_id, app_sp_id, secret_key_id, check_pending) \
                     values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
                )
                .bind(t.id)
                .bind(&t.name)
                .bind(&t.host)
                .bind(&t.tenant_id)
                .bind(&t.client_id)
                .bind(t.secret.0)
                .bind(t.secret_expires)
                .bind(t.set_by.0)
                .bind(if t.setup.is_some() {
                    SetUpBy::Signin.as_str()
                } else {
                    SetUpBy::Manual.as_str()
                })
                .bind(t.setup.as_ref().map(|s| &s.app_object_id))
                .bind(t.setup.as_ref().map(|s| &s.app_sp_id))
                .bind(t.setup.as_ref().map(|s| &s.secret_key_id))
                .bind(t.check_pending)
                .execute(&mut *tx)
                .await
                .map_err(refused)?;
                None
            }
            Some(old) => {
                sqlx::query(
                    "update graph_tenants set name = $2, host = $3, tenant_id = $4, \
                         client_id = $5, secret = $6, secret_expires = $7, set_by = $8, \
                         set_at = now(), \
                         set_up_by = case when $9 then 'signin' else set_up_by end, \
                         app_object_id = coalesce($10, app_object_id), \
                         app_sp_id = coalesce($11, app_sp_id), \
                         secret_key_id = case when $12::text is not null then $12 \
                                              when secret <> $6 then null \
                                              else secret_key_id end, \
                         check_pending = $13 \
                     where id = $1",
                )
                .bind(t.id)
                .bind(&t.name)
                .bind(&t.host)
                .bind(&t.tenant_id)
                .bind(&t.client_id)
                .bind(t.secret.0)
                .bind(t.secret_expires)
                .bind(t.set_by.0)
                .bind(t.setup.is_some())
                .bind(t.setup.as_ref().map(|s| &s.app_object_id))
                .bind(t.setup.as_ref().map(|s| &s.app_sp_id))
                .bind(t.setup.as_ref().map(|s| &s.secret_key_id))
                .bind(t.check_pending)
                .execute(&mut *tx)
                .await
                .map_err(refused)?;
                (old != t.secret.0).then_some(SecretId(old))
            }
        };
        tx.commit().await?;
        Ok(replaced)
    }

    /// Removes the tenant `id` and answers its secret, which the caller forgets. `NotFound`
    /// if it is not recorded; `InUse` while an approved library belongs to it.
    pub async fn remove_graph_tenant(&self, id: Uuid) -> Result<SecretId, AccessError> {
        let mut tx = self.pool().begin().await?;
        let secret: Option<Uuid> =
            sqlx::query_scalar("select secret from graph_tenants where id = $1 for update")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(secret) = secret else {
            return Err(AccessError::NotFound);
        };
        let used: bool =
            sqlx::query_scalar("select exists (select 1 from graph_libraries where tenant = $1)")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if used {
            return Err(AccessError::InUse);
        }
        sqlx::query("delete from graph_tenants where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(SecretId(secret))
    }

    /// Swaps the tenant's client secret, its key id and its expiry date in one update and
    /// answers what was replaced, which the caller forgets (and removes in Microsoft).
    /// `NotFound` when the tenant is gone.
    pub async fn renew_graph_secret(
        &self,
        tenant: Uuid,
        secret: SecretId,
        key_id: &str,
        expires: Date,
    ) -> Result<RenewedSecret, AccessError> {
        let row = sqlx::query(
            "update graph_tenants t set secret = $2, secret_key_id = $3, secret_expires = $4 \
             from (select secret, secret_key_id from graph_tenants where id = $1 for update) o \
             where t.id = $1 returning o.secret as old_secret, o.secret_key_id as old_key_id",
        )
        .bind(tenant)
        .bind(secret.0)
        .bind(key_id)
        .bind(expires)
        .fetch_optional(self.pool())
        .await
        .map_err(refused)?;
        let Some(row) = row else {
            return Err(AccessError::NotFound);
        };
        Ok(RenewedSecret {
            old_secret: SecretId(row.try_get("old_secret")?),
            old_key_id: row.try_get("old_key_id")?,
        })
    }

    /// Sets whether Microsoft has yet to let the tenant's app sign in. Nothing happens for a
    /// tenant that is not there.
    pub async fn set_graph_check_pending(
        &self,
        tenant: Uuid,
        pending: bool,
    ) -> Result<(), DbError> {
        sqlx::query("update graph_tenants set check_pending = $2 where id = $1")
            .bind(tenant)
            .bind(pending)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The approved libraries, by name.
    pub async fn graph_libraries(&self) -> Result<Vec<GraphLibrary>, DbError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {LIBRARY_COLUMNS} from graph_libraries order by name, id"
        )))
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(library_from_row)
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// The ShareCraft libraries connected through each approval: the approval, the library and
    /// its name, by approval and name.
    pub async fn graph_connections(&self) -> Result<Vec<(Uuid, NodeId, String)>, DbError> {
        let rows = sqlx::query(
            "select g.approval, g.library_id, n.name \
             from source_graph g join nodes n on n.id = g.library_id \
             order by g.approval, n.name, g.library_id",
        )
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("approval")?,
                    NodeId(row.try_get("library_id")?),
                    row.try_get("name")?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// Approves the library `l` and answers the approval's id. `NotFound` for an unknown
    /// tenant, `Exists` when that drive is approved already, `TooMany` beyond
    /// [`MAX_GRAPH_LIBRARIES`], `InvalidSetting` for a value the table refuses.
    pub async fn approve_graph_library(&self, l: &NewGraphLibrary) -> Result<Uuid, AccessError> {
        let id = Uuid::new_v4();
        let mut tx = self.pool().begin().await?;
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('graph-libraries', 0))")
            .execute(&mut *tx)
            .await?;
        let taken: bool = sqlx::query_scalar(
            "select exists (select 1 from graph_libraries where tenant = $1 and drive_id = $2)",
        )
        .bind(l.tenant)
        .bind(&l.drive_id)
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            return Err(AccessError::Exists);
        }
        let count: i64 = sqlx::query_scalar("select count(*) from graph_libraries")
            .fetch_one(&mut *tx)
            .await?;
        if usize::try_from(count).is_ok_and(|count| count >= MAX_GRAPH_LIBRARIES) {
            return Err(AccessError::TooMany(MAX_GRAPH_LIBRARIES));
        }
        sqlx::query(
            "insert into graph_libraries \
                 (id, tenant, site_id, drive_id, name, web_url, approved_by) \
             values ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id)
        .bind(l.tenant)
        .bind(&l.site_id)
        .bind(&l.drive_id)
        .bind(&l.name)
        .bind(&l.web_url)
        .bind(l.approved_by.0)
        .execute(&mut *tx)
        .await
        .map_err(refused)?;
        tx.commit().await?;
        Ok(id)
    }

    /// Withdraws the approval `id`. The libraries connected through it stop
    /// (`not_connected`, with [`GRAPH_WITHDRAWN`]), lose their Graph state and keep what they
    /// show. Answers the libraries stopped; none if the approval is not there.
    pub async fn withdraw_graph_library(&self, id: Uuid) -> Result<Vec<NodeId>, DbError> {
        let mut tx = self.pool().begin().await?;
        let libraries: Vec<Uuid> = sqlx::query_scalar(
            "select g.library_id from source_graph g \
             join library_sources s on s.library_id = g.library_id \
             where g.approval = $1 order by g.library_id for update of s",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        if !libraries.is_empty() {
            sqlx::query(
                "update library_sources set state = 'not_connected', last_error = $2, \
                     retry_at = null, next_check_at = null, generation = generation + 1 \
                 where library_id = any($1)",
            )
            .bind(&libraries)
            .bind(GRAPH_WITHDRAWN)
            .execute(&mut *tx)
            .await?;
            // Its item rows go with it (by cascade): a walk of a library that is no longer
            // approved is never resumed.
            sqlx::query("delete from source_graph where approval = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("delete from graph_libraries where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(libraries.into_iter().map(NodeId).collect())
    }

    /// Connects the library `s.library` to an approved SharePoint library, as
    /// [`Db::connect_source`] connects the other kinds, in one transaction that also records
    /// `g`. `s.kind` must be `SharePoint`, read-only, with no location and no token.
    /// `NotFound` when the approval is not there.
    pub async fn connect_graph_source(
        &self,
        s: &NewSource,
        g: &NewGraphState,
    ) -> Result<(), AccessError> {
        self.connect_source_inner(s, true, None, Some(g)).await
    }

    /// The Graph state of `library`; `None` if it is not a SharePoint library, or was stopped
    /// by a withdrawn approval.
    pub async fn graph_state(&self, library: NodeId) -> Result<Option<GraphState>, DbError> {
        let row = sqlx::query(
            "select library_id, approval, folder_id, show_restricted, delta_link, cursor, \
                    resyncing, generation \
             from source_graph where library_id = $1",
        )
        .bind(library.0)
        .fetch_optional(self.pool())
        .await?;
        row.map(|row| {
            Ok::<_, sqlx::Error>(GraphState {
                library: NodeId(row.try_get("library_id")?),
                approval: row.try_get("approval")?,
                folder_id: row.try_get("folder_id")?,
                show_restricted: row.try_get("show_restricted")?,
                delta_link: row.try_get("delta_link")?,
                cursor: row.try_get("cursor")?,
                resyncing: row.try_get("resyncing")?,
                generation: row.try_get("generation")?,
            })
        })
        .transpose()
        .map_err(DbError::from)
    }

    /// Applies one page of a library's delta walk, all in one transaction: the live items
    /// are written as seen in `generation`, the deleted ones are marked, and the cursor is
    /// stored. A page that carries `delta_link` ends the walk: when it was a resync, every
    /// item the walk did not see is marked deleted too; the link is stored and the cursor and
    /// the resync flag are cleared. `false`, with nothing written, when the library's
    /// generation is not `generation` (a resync began meanwhile) or it has no Graph state.
    pub async fn apply_graph_page(
        &self,
        library: NodeId,
        generation: i64,
        items: &[GraphItem],
        cursor: Option<&str>,
        delta_link: Option<&str>,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        let current: Option<(i64, bool)> = sqlx::query_as(
            "select generation, resyncing from source_graph where library_id = $1 for update",
        )
        .bind(library.0)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((current, resyncing)) = current else {
            return Ok(false);
        };
        if current != generation {
            return Ok(false);
        }
        // The last word about an item in this page stands.
        let mut last: HashMap<&str, usize> = HashMap::new();
        for (at, item) in items.iter().enumerate() {
            last.insert(item.id.as_str(), at);
        }
        let kept: Vec<&GraphItem> = items
            .iter()
            .enumerate()
            .filter(|(at, item)| last.get(item.id.as_str()) == Some(at))
            .map(|(_, item)| item)
            .collect();
        for chunk in kept.chunks(ITEMS_PER_INSERT) {
            let rows = chunk
                .iter()
                .map(|item| {
                    let size = i64::try_from(item.size).map_err(DbError::new)?;
                    Ok((*item, size))
                })
                .collect::<Result<Vec<_>, DbError>>()?;
            let mut query = QueryBuilder::<Postgres>::new(
                "insert into source_graph_items \
                     (library_id, id, parent_id, name, kind, size, etag, quick_xor, mtime_ns, \
                      is_root, deleted, own_permissions, flagged, checked_out_by, modified_by, \
                      web_url, seen) ",
            );
            query.push_values(&rows, |mut row, (item, size)| {
                row.push_bind(library.0)
                    .push_bind(&item.id)
                    .push_bind(&item.parent_id)
                    .push_bind(&item.name)
                    .push_bind(item.kind.as_str())
                    .push_bind(*size)
                    .push_bind(&item.etag)
                    .push_bind(&item.quick_xor)
                    .push_bind(item.mtime_ns)
                    .push_bind(item.is_root)
                    .push_bind(item.deleted)
                    .push_bind(item.own_permissions)
                    .push_bind(item.flagged)
                    .push_bind(&item.checked_out_by)
                    .push_bind(&item.modified_by)
                    .push_bind(&item.web_url)
                    .push_bind(generation);
            });
            // A deleted item is reported with little more than its id: what is known of it
            // stays, and only the mark and the sighting change.
            let keep = |column: &str| {
                format!(
                    "{column} = case when excluded.deleted then source_graph_items.{column} \
                     else excluded.{column} end"
                )
            };
            let columns = [
                "parent_id",
                "name",
                "kind",
                "size",
                "etag",
                "quick_xor",
                "mtime_ns",
                "is_root",
                "own_permissions",
                "flagged",
                "checked_out_by",
                "modified_by",
                "web_url",
            ]
            .map(keep)
            .join(", ");
            query.push(
                " on conflict (library_id, id) do update set deleted = excluded.deleted, \
                  seen = excluded.seen, ",
            );
            query.push(columns);
            query.build().execute(&mut *tx).await?;
        }
        match delta_link {
            Some(link) => {
                if resyncing {
                    sqlx::query(
                        "update source_graph_items set deleted = true \
                         where library_id = $1 and seen < $2 and not deleted",
                    )
                    .bind(library.0)
                    .bind(generation)
                    .execute(&mut *tx)
                    .await?;
                }
                sqlx::query(
                    "update source_graph set delta_link = $2, cursor = null, resyncing = false \
                     where library_id = $1",
                )
                .bind(library.0)
                .bind(link)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query("update source_graph set cursor = $2 where library_id = $1")
                    .bind(library.0)
                    .bind(cursor)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Starts a full walk of `library`: both links are cleared, the walk is marked, and the
    /// generation moves, so a page fetched before is refused. Answers the new generation.
    pub async fn begin_graph_resync(&self, library: NodeId) -> Result<i64, DbError> {
        Ok(sqlx::query_scalar(
            "update source_graph set delta_link = null, cursor = null, resyncing = true, \
                 generation = generation + 1 \
             where library_id = $1 returning generation",
        )
        .bind(library.0)
        .fetch_one(self.pool())
        .await?)
    }

    /// The items of `library` that are not deleted, by id.
    pub async fn graph_items(&self, library: NodeId) -> Result<Vec<GraphItem>, DbError> {
        let rows = sqlx::query(
            "select id, parent_id, name, kind, size, etag, quick_xor, mtime_ns, is_root, \
                    deleted, own_permissions, flagged, checked_out_by, modified_by, web_url \
             from source_graph_items where library_id = $1 and not deleted order by id",
        )
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(item_from_row)
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// The item `id` of `library` as the last walk saw it, if it is there and not deleted.
    pub async fn graph_item(
        &self,
        library: NodeId,
        id: &str,
    ) -> Result<Option<GraphItem>, DbError> {
        let row = sqlx::query(
            "select id, parent_id, name, kind, size, etag, quick_xor, mtime_ns, is_root, \
                    deleted, own_permissions, flagged, checked_out_by, modified_by, web_url \
             from source_graph_items where library_id = $1 and id = $2 and not deleted",
        )
        .bind(library.0)
        .bind(id)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(item_from_row).transpose()?)
    }

    /// The item `id` of `library` and every item above it, nearest first, up to the library's top
    /// folder: what a read needs to be sure the item is still one the library shows. Deleted
    /// items are not in it, so an item with a deleted parent ends the chain; nothing is
    /// answered for an item that is not there or is deleted. At most 500 levels.
    pub async fn graph_chain(&self, library: NodeId, id: &str) -> Result<Vec<GraphItem>, DbError> {
        let rows = sqlx::query(
            "with recursive up as ( \
                 select id, parent_id, name, kind, size, etag, quick_xor, mtime_ns, is_root, \
                        deleted, own_permissions, flagged, checked_out_by, modified_by, web_url, \
                        0 as depth \
                 from source_graph_items where library_id = $1 and id = $2 and not deleted \
               union all \
                 select p.id, p.parent_id, p.name, p.kind, p.size, p.etag, p.quick_xor, \
                        p.mtime_ns, p.is_root, p.deleted, p.own_permissions, p.flagged, \
                        p.checked_out_by, p.modified_by, p.web_url, up.depth + 1 \
                 from up join source_graph_items p \
                      on p.library_id = $1 and p.id = up.parent_id and not p.deleted \
                 where up.depth < 500 \
             ) select id, parent_id, name, kind, size, etag, quick_xor, mtime_ns, is_root, \
                      deleted, own_permissions, flagged, checked_out_by, modified_by, web_url \
               from up order by depth",
        )
        .bind(library.0)
        .bind(id)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(item_from_row)
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// The libraries connected through the approval `approval` and the folder each shows (its
    /// driveItem id; `None` for the whole library), by library.
    pub async fn graph_folders(
        &self,
        approval: Uuid,
    ) -> Result<Vec<(NodeId, Option<String>)>, DbError> {
        let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(
            "select library_id, folder_id from source_graph where approval = $1 \
             order by library_id",
        )
        .bind(approval)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, folder)| (NodeId(id), folder))
            .collect())
    }

    /// Counts a finished read of `library` for its schedule and answers the quiet reads in a
    /// row: a read that found `quiet` (nothing changed) adds one (to at most 32, where the
    /// interval is at its cap whatever the count); any other starts the count over. Kept in the
    /// table, so a restart keeps it. Zero when the library has no Graph state.
    pub async fn graph_quiet_step(&self, library: NodeId, quiet: bool) -> Result<u32, DbError> {
        let count: Option<i32> = sqlx::query_scalar(
            "update source_graph set quiet_polls = case when $2 then least(quiet_polls + 1, 32) \
                                                        else 0 end \
             where library_id = $1 returning quiet_polls",
        )
        .bind(library.0)
        .bind(quiet)
        .fetch_optional(self.pool())
        .await?;
        Ok(count
            .and_then(|count| u32::try_from(count).ok())
            .unwrap_or(0))
    }

    /// Starts the count of quiet reads of `library` over ("Update now", a settings change).
    pub async fn reset_graph_quiet(&self, library: NodeId) -> Result<(), DbError> {
        sqlx::query("update source_graph set quiet_polls = 0 where library_id = $1")
            .bind(library.0)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Sets whether `library` shows the items that have SharePoint permissions of their own. The
    /// connection's generation moves on (a sync under way records nothing of its result) and the
    /// count of quiet reads starts over. `false` when the library has no Graph state (it is not
    /// a SharePoint library, or its approval was withdrawn).
    pub async fn set_graph_show_restricted(
        &self,
        library: NodeId,
        show: bool,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        let done = sqlx::query(
            "update source_graph set show_restricted = $2, quiet_polls = 0 where library_id = $1",
        )
        .bind(library.0)
        .bind(show)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(
            "update library_sources set generation = generation + 1, last_checked_at = null, \
                 next_check_at = null where library_id = $1",
        )
        .bind(library.0)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    fn file(quick_xor: Option<&str>, mtime_ns: Option<i64>) -> GraphItem {
        GraphItem {
            id: "01A".into(),
            parent_id: Some("01R".into()),
            name: "a.txt".into(),
            kind: GraphKind::File,
            size: 12,
            etag: Some("\"{01A},3\"".into()),
            quick_xor: quick_xor.map(str::to_owned),
            mtime_ns,
            is_root: false,
            deleted: false,
            own_permissions: false,
            flagged: false,
            checked_out_by: None,
            modified_by: None,
            web_url: None,
        }
    }

    #[test]
    fn a_tag_names_the_content_or_else_the_time_never_the_etag() {
        let hashed = graph_tag(&file(Some("aGFzaA+/=="), Some(5)));
        assert_eq!(hashed, "q12-aGFzaA+/==");
        assert_eq!(
            graph_tag_parts(&hashed, 12),
            Some(GraphTag::Quick("aGFzaA+/==".into()))
        );
        let timed = graph_tag(&file(None, Some(1_700_000_000_000_000_000)));
        assert_eq!(timed, "m12-1700000000000000000");
        assert_eq!(
            graph_tag_parts(&timed, 12),
            Some(GraphTag::Modified(1_700_000_000_000_000_000))
        );
        assert_eq!(graph_tag(&file(None, None)), "m12-0");
        // Another size, another kind of tag, or nothing after the size: not a SharePoint tag.
        assert_eq!(graph_tag_parts(&hashed, 13), None);
        assert_eq!(graph_tag_parts("x12-5", 12), None);
        assert_eq!(graph_tag_parts("q12-", 12), None);
        assert_eq!(graph_tag_parts("m12-soon", 12), None);
    }
}
