//! The Admin centre's view of connected storage: every library kept in step with outside
//! storage (GitHub, a file share, S3 or SharePoint), across all sites, with where it reads
//! from, how its last sync went and what is waiting to be written.

use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use collab_core::ids::NodeId;

use crate::{Db, DbError, SourceKind, SourceMode, SourceState};

/// One connected library, as the Admin centre lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedLibrary {
    pub library: NodeId,
    pub library_name: String,
    pub site: NodeId,
    pub site_name: String,
    /// The site is archived: its libraries are not synced.
    pub site_archived: bool,
    pub kind: SourceKind,
    pub mode: SourceMode,
    pub state: SourceState,
    /// Where it reads from, in words: `owner/repo`, a share path, `endpoint: bucket/prefix` or
    /// `connection: library`. Never a secret.
    pub place: String,
    /// The name of the approved S3 storage or Microsoft 365 connection it uses, if any.
    pub via: Option<String>,
    pub last_checked_at: Option<OffsetDateTime>,
    pub last_synced_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    pub retry_at: Option<OffsetDateTime>,
    pub next_check_at: Option<OffsetDateTime>,
    pub files: i64,
    pub bytes: i64,
    pub hidden: i64,
    /// What the files left out are, counted by reason (`{"hidden": 2, …}`).
    pub hidden_detail: serde_json::Value,
    pub poll_seconds: i32,
    /// `ok`, `blocked` or `away`: whether changes can be written to the storage now.
    pub write_state: String,
    pub write_error: Option<String>,
    pub connected_by: Option<String>,
    /// Changes made in ShareCraft and not yet in the storage, and how many of them failed.
    pub writes_pending: i64,
    pub writes_failed: i64,
}

/// A change made in ShareCraft that is not yet in a library's storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingChange {
    /// The file or folder it is about.
    pub node: NodeId,
    /// Its name now (still there or in the recycle bin).
    pub name: String,
    /// `file` (new or changed content), `folder`, `rename` or `delete`.
    pub what: String,
    /// `saving` (to be written, or being written) or `failed`.
    pub state: String,
    pub error: Option<String>,
    pub attempts: i32,
    pub next_try_at: Option<OffsetDateTime>,
    pub since: OffsetDateTime,
    pub by: Option<String>,
}

impl Db {
    /// How many live sites (archived ones included, deleted ones not) were made from each
    /// template, by the template's id or built-in name.
    pub async fn template_use(&self) -> Result<std::collections::HashMap<String, i64>, DbError> {
        let rows = sqlx::query(
            "select s.template, count(*) as sites from sites s join nodes n on n.id = s.id \
             where n.deleted_at is null and s.template is not null group by s.template",
        )
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| Ok((row.try_get("template")?, row.try_get("sites")?)))
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// The changes waiting to be written to `library`'s storage, failed first, then oldest first.
    pub async fn waiting_changes(&self, library: NodeId) -> Result<Vec<WaitingChange>, DbError> {
        let rows = sqlx::query(
            "select * from ( \
               select w.node_id, n.name, 'file' as what, \
                      case when w.state = 'failed' then 'failed' else 'saving' end as state, \
                      w.error, w.attempts, w.next_try_at, w.first_staged_at as since, u.name as by \
               from source_writes w join nodes n on n.id = w.node_id left join users u on u.id = w.by_user \
               where w.library_id = $1 \
               union all \
               select o.node_id, n.name, o.kind as what, \
                      case when o.state = 'failed' then 'failed' else 'saving' end as state, \
                      o.error, o.attempts, o.next_try_at, o.made_at as since, u.name as by \
               from sharepoint_ops o join nodes n on n.id = o.node_id left join users u on u.id = o.by_user \
               where o.library_id = $1 \
             ) c order by (c.state = 'failed') desc, c.since \
             limit 200",
        )
        .bind(library.0)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| {
                Ok(WaitingChange {
                    node: NodeId(row.try_get::<Uuid, _>("node_id")?),
                    name: row.try_get("name")?,
                    what: row.try_get("what")?,
                    state: row.try_get("state")?,
                    error: row.try_get("error")?,
                    attempts: row.try_get("attempts")?,
                    next_try_at: row.try_get("next_try_at")?,
                    since: row.try_get("since")?,
                    by: row.try_get("by")?,
                })
            })
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// Every connected library in a live site, by site name and then library name.
    pub async fn connected_libraries(&self) -> Result<Vec<ConnectedLibrary>, DbError> {
        let rows = sqlx::query(
            "select s.library_id, l.name as library_name, l.site_id, site.name as site_name, \
                    (st.archived_at is not null) as site_archived, \
                    s.kind, s.mode, s.state, s.owner, s.repo, s.folder, s.location, \
                    s3.endpoint, s3.bucket, s3.prefix, gl.name as graph_library, gt.name as graph_tenant, \
                    s.last_checked_at, s.last_synced_at, s.last_error, s.retry_at, s.next_check_at, \
                    s.files, s.bytes, s.hidden, s.hidden_detail, s.poll_seconds, s.write_state, s.write_error, \
                    u.name as connected_by, \
                    (select count(*) from source_writes w where w.library_id = s.library_id) \
                      + (select count(*) from sharepoint_ops o where o.library_id = s.library_id) \
                      as writes_pending, \
                    (select count(*) from source_writes w where w.library_id = s.library_id and w.state = 'failed') \
                      + (select count(*) from sharepoint_ops o where o.library_id = s.library_id and o.state = 'failed') \
                      as writes_failed \
             from library_sources s \
             join nodes l on l.id = s.library_id \
             join nodes site on site.id = l.site_id \
             left join sites st on st.id = l.site_id \
             left join source_s3 s3 on s3.library_id = s.library_id \
             left join source_graph sg on sg.library_id = s.library_id \
             left join graph_libraries gl on gl.id = sg.approval \
             left join graph_tenants gt on gt.id = gl.tenant \
             left join users u on u.id = s.connected_by \
             where l.deleted_at is null and site.deleted_at is null \
             order by lower(site.name), lower(l.name)",
        )
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(connected_from_row)
            .collect::<Result<_, _>>()
            .map_err(DbError::from)
    }
}

fn decode(what: &str, value: &str) -> sqlx::Error {
    sqlx::Error::Decode(format!("unknown {what} {value:?}").into())
}

fn connected_from_row(row: &sqlx::postgres::PgRow) -> Result<ConnectedLibrary, sqlx::Error> {
    let kind_word: String = row.try_get("kind")?;
    let kind = SourceKind::parse(&kind_word).ok_or_else(|| decode("source kind", &kind_word))?;
    let mode_word: String = row.try_get("mode")?;
    let mode = SourceMode::parse(&mode_word).ok_or_else(|| decode("source mode", &mode_word))?;
    let state_word: String = row.try_get("state")?;
    let state =
        SourceState::parse(&state_word).ok_or_else(|| decode("source state", &state_word))?;
    let owner: String = row.try_get("owner")?;
    let repo: String = row.try_get("repo")?;
    let folder: String = row.try_get("folder")?;
    let location: Option<String> = row.try_get("location")?;
    let endpoint: Option<String> = row.try_get("endpoint")?;
    let bucket: Option<String> = row.try_get("bucket")?;
    let prefix: Option<String> = row.try_get("prefix")?;
    let graph_library: Option<String> = row.try_get("graph_library")?;
    let graph_tenant: Option<String> = row.try_get("graph_tenant")?;
    let (place, via) = match kind {
        SourceKind::Github => {
            let mut place = format!("{owner}/{repo}");
            if !folder.is_empty() {
                place.push('/');
                place.push_str(folder.trim_matches('/'));
            }
            (place, None)
        }
        SourceKind::Share => (location.unwrap_or(folder), None),
        SourceKind::S3 => {
            let bucket = bucket.unwrap_or_default();
            let prefix = prefix.unwrap_or_default();
            (
                format!("{bucket}/{prefix}")
                    .trim_end_matches('/')
                    .to_owned(),
                endpoint,
            )
        }
        SourceKind::SharePoint => (graph_library.unwrap_or_default(), graph_tenant),
    };
    let library: Uuid = row.try_get("library_id")?;
    let site: Uuid = row.try_get("site_id")?;
    Ok(ConnectedLibrary {
        library: NodeId(library),
        library_name: row.try_get("library_name")?,
        site: NodeId(site),
        site_name: row.try_get("site_name")?,
        site_archived: row
            .try_get::<Option<bool>, _>("site_archived")?
            .unwrap_or(false),
        kind,
        mode,
        state,
        place,
        via,
        last_checked_at: row.try_get("last_checked_at")?,
        last_synced_at: row.try_get("last_synced_at")?,
        last_error: row.try_get("last_error")?,
        retry_at: row.try_get("retry_at")?,
        next_check_at: row.try_get("next_check_at")?,
        files: row.try_get("files")?,
        bytes: row.try_get("bytes")?,
        hidden: row.try_get("hidden")?,
        hidden_detail: row.try_get("hidden_detail")?,
        poll_seconds: row.try_get("poll_seconds")?,
        write_state: row.try_get("write_state")?,
        write_error: row.try_get("write_error")?,
        connected_by: row.try_get("connected_by")?,
        writes_pending: row
            .try_get::<Option<i64>, _>("writes_pending")?
            .unwrap_or(0),
        writes_failed: row.try_get::<Option<i64>, _>("writes_failed")?.unwrap_or(0),
    })
}
