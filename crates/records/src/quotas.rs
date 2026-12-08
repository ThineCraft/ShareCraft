//! Site quotas: how many bytes each site holds and may hold.
//!
//! A site's usage (`used`) is the sum of every ordinary document version and every accepted
//! list-item save in it. Document versions count live and in the bins, inline old versions
//! included; connected libraries are exempt until they are disconnected, a purged document's
//! versions are given back, and a file moved to another site takes its versions' sizes there. A
//! save, upload or copy first
//! reserves its bytes ([`Db::reserve_bytes`]) with the site's row locked `FOR UPDATE`, refused
//! (`QuotaError::Exceeded`) when the site would go over its quota; once its commit is in, the
//! reservation becomes usage, and a failure releases it. An open upload session holds its
//! declared size reserved, not what it has received so far: a session that is abandoned without
//! being ended holds that quota until it is swept, a day after its last chunk. Checkpoints of the live text room are counted without being
//! reserved ([`Db::add_usage`]): they are never refused.
//!
//! Locking order (extending the tree's): node rows, then link rows, then `site_usage` rows by
//! site id, then groups, then roles. The rows here can always be rebuilt: `used` from the sizes
//! of the recorded revisions ([`Db::rebuild_usage`], when a flag asks for it), `reserved` from
//! the open upload sessions at each start ([`Db::reset_reservations`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use collab_core::ids::{DocId, NodeId, UserId};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::events::record;
use crate::{AccessError, Db, DbError, NewEvent, NodeRow};

/// The share of its quota from which a site's owners are warned, in percent.
pub const QUOTA_WARNING_PERCENT: u64 = 90;

/// The flag set by the upgrade to quotas, asking for the first rebuild of usage.
const USAGE_UPGRADE: &str = "upgrade";
/// The flag set when a change of usage could not be written.
const USAGE_DIRTY: &str = "dirty";

/// A site's storage as its row holds it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SiteUsage {
    /// Bytes held by every version of every item in the site, live and in its bins.
    pub used: u64,
    /// Bytes set aside by saves, uploads and copies under way, and open upload sessions.
    pub reserved: u64,
    /// The most the site may hold; `None` for no limit.
    pub quota: Option<u64>,
}

impl SiteUsage {
    /// Whether `bytes` more fit under the quota, with what is used and reserved.
    #[must_use]
    pub fn has_room(&self, bytes: u64) -> bool {
        fits(self.used, self.reserved, self.quota, bytes)
    }

    /// Whether the site has used [`QUOTA_WARNING_PERCENT`] of its quota or more.
    #[must_use]
    pub fn near_quota(&self) -> bool {
        self.quota.is_some_and(|quota| {
            u128::from(self.used) * 100 >= u128::from(quota) * u128::from(QUOTA_WARNING_PERCENT)
        })
    }
}

/// Bytes set aside against a site's quota. It must end in [`Db::commit_reservation`] (the
/// bytes were stored) or [`Db::release_reservation`] (they were not); a server that stops
/// first drops it at its next start.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub struct Reservation {
    site: NodeId,
    bytes: u64,
}

impl Reservation {
    /// The reservation of `bytes` in `site`, already made.
    pub(crate) fn new(site: NodeId, bytes: u64) -> Self {
        Self { site, bytes }
    }

    /// The site the bytes are set aside in.
    #[must_use]
    pub fn site(&self) -> NodeId {
        self.site
    }

    /// How many bytes are set aside.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// Why bytes could not be reserved.
#[derive(Debug, thiserror::Error)]
pub enum QuotaError {
    /// The site would go over its quota.
    #[error("the site's storage quota would be exceeded")]
    Exceeded,
    #[error(transparent)]
    Db(#[from] DbError),
}

impl From<sqlx::Error> for QuotaError {
    fn from(e: sqlx::Error) -> Self {
        QuotaError::Db(e.into())
    }
}

/// A byte count as the database stores it.
fn column(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// A byte count read from the database, where the checks keep it from being negative.
fn bytes_of(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Whether the source schema has been installed. Migration tests exercise quota operations on
/// older schemas, where connected-library exemptions do not exist yet.
async fn source_schema_exists(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select to_regclass('library_sources') is not null")
        .fetch_one(conn)
        .await
}

/// Whether `extra` more bytes fit in a site holding `used` and `reserved` under `quota`.
pub(crate) fn fits(used: u64, reserved: u64, quota: Option<u64>, extra: u64) -> bool {
    quota.is_none_or(|quota| {
        u128::from(used) + u128::from(reserved) + u128::from(extra) <= u128::from(quota)
    })
}

/// Creates the usage rows of `sites` that are missing, then locks them all `FOR UPDATE`, by
/// site id.
pub(crate) async fn lock_usage(
    conn: &mut PgConnection,
    sites: &[NodeId],
) -> Result<(), sqlx::Error> {
    if sites.is_empty() {
        return Ok(());
    }
    let mut ids: Vec<Uuid> = sites.iter().map(|s| s.0).collect();
    ids.sort_unstable();
    ids.dedup();
    sqlx::query(
        "insert into site_usage (site_id) select unnest($1::uuid[]) order by 1 \
         on conflict do nothing",
    )
    .bind(&ids)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "select site_id from site_usage where site_id = any($1) order by site_id for update",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(())
}

/// The usage row of `site`, locked `FOR UPDATE` (created if missing).
pub(crate) async fn locked_usage(
    conn: &mut PgConnection,
    site: NodeId,
) -> Result<SiteUsage, sqlx::Error> {
    lock_usage(&mut *conn, &[site]).await?;
    let (used, reserved, quota): (i64, i64, Option<i64>) =
        sqlx::query_as("select used, reserved, quota from site_usage where site_id = $1")
            .bind(site.0)
            .fetch_one(&mut *conn)
            .await?;
    let identities = live_identity_bytes(&mut *conn, site).await?;
    Ok(SiteUsage {
        used: bytes_of(used).saturating_add(identities),
        reserved: bytes_of(reserved),
        quota: quota.map(bytes_of),
    })
}

/// The live-checkpoint identity data held for the documents of `site`. It is stored bytes
/// like a version's, so it counts as used: read where usage is judged rather than kept in
/// `used`, so dropping it, moving or purging its document needs no bookkeeping.
pub(crate) async fn live_identity_bytes(
    conn: &mut PgConnection,
    site: NodeId,
) -> Result<u64, sqlx::Error> {
    let installed: bool = sqlx::query_scalar("select to_regclass('live_checkpoints') is not null")
        .fetch_one(&mut *conn)
        .await?;
    if !installed {
        return Ok(0);
    }
    let bytes: i64 = sqlx::query_scalar(
        "select coalesce(sum(octet_length(c.session_data)), 0)::bigint \
         from live_checkpoints c join nodes n on n.id = c.document_id \
         where n.site_id = $1 and octet_length(c.session_data) > 0",
    )
    .bind(site.0)
    .fetch_one(conn)
    .await?;
    Ok(bytes_of(bytes))
}

/// Adds `delta` (which may be negative) to the reserved bytes of `site`, never below zero.
pub(crate) async fn change_reserved(
    conn: &mut PgConnection,
    site: NodeId,
    delta: i64,
) -> Result<(), sqlx::Error> {
    // The row is locked by the update; the value before it tells whether it went below zero.
    let clamped: Option<bool> = sqlx::query_scalar(
        "with before as (select reserved from site_usage where site_id = $1 for update) \
         update site_usage set reserved = greatest(site_usage.reserved + $2, 0) \
         from before where site_id = $1 returning before.reserved + $2 < 0",
    )
    .bind(site.0)
    .bind(delta)
    .fetch_optional(conn)
    .await?;
    if clamped == Some(true) {
        // Reservations were given back that were never made: a fault, not a refusal. The
        // count stays at zero; the next start sets it from the open sessions again.
        eprintln!(
            "sharecraft-server: warning: the reserved bytes of site {} would have gone below zero",
            site.0
        );
    }
    Ok(())
}

/// What a tree change does to sites' usage: the documents it purges (whose versions are given
/// back to their site) and the documents it moves to another site (whose versions' sizes go
/// with them). Worked out by [`usage_changes`] once the rows are locked, applied by
/// [`apply_usage_changes`] with the change.
#[derive(Clone, Debug, Default)]
pub(crate) struct UsageChanges {
    /// By site, the nodes it purges that were not purged before.
    freed: BTreeMap<NodeId, Vec<Uuid>>,
    /// By (site before, site after), the nodes it moves between sites.
    moved: BTreeMap<(NodeId, NodeId), Vec<Uuid>>,
}

/// Works out the usage `rows` change (see [`UsageChanges`]) and locks the usage rows of every
/// site involved, by site id. The caller holds the node rows `FOR UPDATE`.
pub(crate) async fn usage_changes(
    conn: &mut PgConnection,
    rows: &[NodeRow],
) -> Result<UsageChanges, sqlx::Error> {
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id.0).collect();
    let before: Vec<(Uuid, Uuid, bool)> =
        sqlx::query_as("select id, site_id, purged_at is not null from nodes where id = any($1)")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?;
    let before: BTreeMap<Uuid, (NodeId, bool)> = before
        .into_iter()
        .map(|(id, site, purged)| (id, (NodeId(site), purged)))
        .collect();
    let exempt: BTreeSet<Uuid> = if source_schema_exists(&mut *conn).await? {
        sqlx::query_scalar(
            "with recursive up(origin, id, parent_id) as ( \
                 select n.id, n.id, n.parent_id from nodes n where n.id = any($1) \
                 union \
                 select up.origin, n.id, n.parent_id from nodes n join up on up.parent_id = n.id \
             ) select distinct up.origin from up \
               join library_sources s on s.library_id = up.id",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect()
    } else {
        BTreeSet::new()
    };
    let mut changes = UsageChanges::default();
    let mut sites = BTreeSet::new();
    for row in rows {
        let Some((site, was_purged)) = before.get(&row.id.0).copied() else {
            continue;
        };
        if row.purged_at.is_some() {
            if !was_purged && !exempt.contains(&row.id.0) {
                changes.freed.entry(site).or_default().push(row.id.0);
                sites.insert(site);
            }
        } else if !was_purged && row.site != site {
            changes
                .moved
                .entry((site, row.site))
                .or_default()
                .push(row.id.0);
            sites.insert(site);
            sites.insert(row.site);
        }
    }
    let sites: Vec<NodeId> = sites.into_iter().collect();
    lock_usage(&mut *conn, &sites).await?;
    Ok(changes)
}

/// The sum of the sizes of every recorded version of the documents `ids` that is not below a
/// connected source library.
async fn versions_size(conn: &mut PgConnection, ids: &[Uuid]) -> Result<i64, sqlx::Error> {
    if !source_schema_exists(&mut *conn).await? {
        return sqlx::query_scalar(
            "select coalesce(sum(size), 0)::bigint from revisions where document_id = any($1)",
        )
        .bind(ids)
        .fetch_one(conn)
        .await;
    }
    sqlx::query_scalar(
        "with recursive up(origin, id, parent_id) as ( \
             select n.id, n.id, n.parent_id from nodes n where n.id = any($1) \
             union \
             select up.origin, n.id, n.parent_id from nodes n join up on up.parent_id = n.id \
         ), exempt as ( \
             select distinct up.origin from up \
             join library_sources s on s.library_id = up.id \
         ) \
         select coalesce(sum(r.size), 0)::bigint from revisions r \
         where r.document_id = any($1) \
           and not exists (select 1 from exempt e where e.origin = r.document_id)",
    )
    .bind(ids)
    .fetch_one(conn)
    .await
}

async fn ordinary_document_usage(
    conn: &mut PgConnection,
    site: NodeId,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "with recursive source_nodes(id) as ( \
             select s.library_id from library_sources s \
             join nodes l on l.id = s.library_id where l.site_id = $1 \
             union \
             select n.id from nodes n join source_nodes s on n.parent_id = s.id \
         ) \
         select coalesce(sum(r.size), 0)::bigint \
         from revisions r join nodes n on n.id = r.document_id \
         where n.site_id = $1 and n.purged_at is null \
           and not exists (select 1 from source_nodes s where s.id = n.id)",
    )
    .bind(site.0)
    .fetch_one(conn)
    .await
}

/// Locks `site`'s usage before a source change and returns the bytes that are not ordinary
/// document versions. Those are list-item bytes, which the source change must preserve.
pub(crate) async fn usage_outside_documents(
    conn: &mut PgConnection,
    site: NodeId,
) -> Result<i64, sqlx::Error> {
    lock_usage(conn, &[site]).await?;
    let used: i64 = sqlx::query_scalar("select used from site_usage where site_id = $1")
        .bind(site.0)
        .fetch_one(&mut *conn)
        .await?;
    let documents = ordinary_document_usage(&mut *conn, site).await?;
    Ok(used.saturating_sub(documents).max(0))
}

/// Recomputes one site's ordinary document usage after a library is connected or disconnected,
/// keeping `outside_documents` (its list-item bytes). The caller reads that value before the
/// source change; its transaction makes the source change and this total visible together.
pub(crate) async fn recompute_site_usage(
    conn: &mut PgConnection,
    site: NodeId,
    outside_documents: i64,
) -> Result<(), sqlx::Error> {
    lock_usage(conn, &[site]).await?;
    let documents = ordinary_document_usage(&mut *conn, site).await?;
    sqlx::query("update site_usage set used = $2 + $3 where site_id = $1")
        .bind(site.0)
        .bind(documents)
        .bind(outside_documents)
        .execute(conn)
        .await?;
    Ok(())
}

/// Applies `changes` to the usage rows [`usage_changes`] locked. With `judged` (a person's
/// change, not a mirror of what Git already holds), a move into a site without room for the
/// versions' bytes under its quota is refused (`QuotaExceeded`), and the caller rolls the change
/// back; purges are never refused. A purge of a document with a version whose size is not
/// recorded yet gives back only what is known and flags the usage for a rebuild.
pub(crate) async fn apply_usage_changes(
    conn: &mut PgConnection,
    changes: &UsageChanges,
    judged: bool,
) -> Result<(), AccessError> {
    let add = |site: NodeId, delta: i64| {
        sqlx::query("update site_usage set used = greatest(used + $2, 0) where site_id = $1")
            .bind(site.0)
            .bind(delta)
    };
    for (site, ids) in &changes.freed {
        let bytes = versions_size(&mut *conn, ids).await?;
        add(*site, -bytes).execute(&mut *conn).await?;
        let unknown: bool = sqlx::query_scalar(
            "select exists (select 1 from revisions where document_id = any($1) and size is null)",
        )
        .bind(ids)
        .fetch_one(&mut *conn)
        .await?;
        if unknown {
            sqlx::query("insert into usage_flags (name) values ($1) on conflict do nothing")
                .bind(USAGE_DIRTY)
                .execute(&mut *conn)
                .await?;
        }
    }
    for ((from, to), ids) in &changes.moved {
        let bytes = versions_size(&mut *conn, ids).await?;
        if judged {
            let (used, reserved, quota): (i64, i64, Option<i64>) =
                sqlx::query_as("select used, reserved, quota from site_usage where site_id = $1")
                    .bind(to.0)
                    .fetch_one(&mut *conn)
                    .await?;
            if !fits(
                bytes_of(used),
                bytes_of(reserved),
                quota.map(bytes_of),
                bytes_of(bytes),
            ) {
                return Err(AccessError::QuotaExceeded);
            }
        }
        add(*from, -bytes).execute(&mut *conn).await?;
        add(*to, bytes).execute(&mut *conn).await?;
    }
    Ok(())
}

impl Db {
    /// The storage of `site`: nothing used, reserved or limited if it has no row yet.
    pub async fn site_usage(&self, site: NodeId) -> Result<SiteUsage, DbError> {
        let mut conn = self.pool().acquire().await?;
        let row: Option<(i64, i64, Option<i64>)> =
            sqlx::query_as("select used, reserved, quota from site_usage where site_id = $1")
                .bind(site.0)
                .fetch_optional(&mut *conn)
                .await?;
        let identities = live_identity_bytes(&mut conn, site).await?;
        let mut usage = row.map_or_else(SiteUsage::default, |(used, reserved, quota)| SiteUsage {
            used: bytes_of(used),
            reserved: bytes_of(reserved),
            quota: quota.map(bytes_of),
        });
        usage.used = usage.used.saturating_add(identities);
        Ok(usage)
    }

    /// Sets the quota of `site` to `quota` bytes (`None`: no limit), for `actor`, who must be an
    /// enabled administrator (`Forbidden`), recording `quota.changed`. `NotFound` unless `site`
    /// is a live site. Answers the quota before. A quota below what the site holds is allowed:
    /// the site then takes nothing more until space is freed.
    pub async fn set_site_quota(
        &self,
        actor: UserId,
        site: NodeId,
        quota: Option<u64>,
    ) -> Result<Option<u64>, AccessError> {
        let mut tx = self.pool().begin().await?;
        let is_site: Option<bool> = sqlx::query_scalar(
            "select kind = 'site' and deleted_at is null from nodes where id = $1 for share",
        )
        .bind(site.0)
        .fetch_optional(&mut *tx)
        .await?;
        if is_site != Some(true) {
            return Err(AccessError::NotFound);
        }
        let admin: Option<bool> = sqlx::query_scalar(
            "select is_admin and disabled_at is null from users where id = $1 for share",
        )
        .bind(actor.0)
        .fetch_optional(&mut *tx)
        .await?;
        if admin != Some(true) {
            return Err(AccessError::Forbidden);
        }
        // An archived site's quota changes for nobody until it is reactivated.
        let archived: Option<bool> =
            sqlx::query_scalar("select archived_at is not null from sites where id = $1 for share")
                .bind(site.0)
                .fetch_optional(&mut *tx)
                .await?;
        if archived == Some(true) {
            return Err(AccessError::Archived);
        }
        let before = locked_usage(&mut tx, site).await?;
        sqlx::query("update site_usage set quota = $2 where site_id = $1")
            .bind(site.0)
            .bind(quota.map(column))
            .execute(&mut *tx)
            .await?;
        record(
            &mut tx,
            NewEvent {
                kind: "quota.changed",
                actor: Some(actor),
                subject: None,
                document: None,
                node: Some(site),
                detail: json!({ "quota": quota, "previous": before.quota }),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(before.quota)
    }

    /// Reserves `bytes` in `site`: refused (`Exceeded`), changing nothing, if what the site
    /// uses and has reserved, with them, would go over its quota. The check and the
    /// reservation are one transaction with the site's row locked, so reservations made at
    /// once never go over together.
    pub async fn reserve_bytes(&self, site: NodeId, bytes: u64) -> Result<Reservation, QuotaError> {
        let mut tx = self.pool().begin().await?;
        let usage = locked_usage(&mut tx, site).await?;
        if !fits(usage.used, usage.reserved, usage.quota, bytes) {
            return Err(QuotaError::Exceeded);
        }
        change_reserved(&mut tx, site, column(bytes)).await?;
        tx.commit().await?;
        Ok(Reservation { site, bytes })
    }

    /// Gives back `reservation`: what it set aside was not stored.
    pub async fn release_reservation(&self, reservation: Reservation) -> Result<(), DbError> {
        let mut conn = self.pool().acquire().await?;
        change_reserved(&mut conn, reservation.site, -column(reservation.bytes)).await?;
        Ok(())
    }

    /// Turns `reservation` into usage, in one statement: what it set aside was stored.
    pub async fn commit_reservation(&self, reservation: Reservation) -> Result<(), DbError> {
        let bytes = column(reservation.bytes);
        sqlx::query(
            "update site_usage set reserved = greatest(reserved - $2, 0), used = used + $2 \
             where site_id = $1",
        )
        .bind(reservation.site.0)
        .bind(bytes)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Adds `bytes` to the usage of the site holding `doc`, whatever its quota: a version of
    /// `doc` was just committed. Nothing for a document with no node or below a connected
    /// library, whose mirrored versions do not consume the site's quota.
    pub async fn add_usage(&self, doc: DocId, bytes: u64) -> Result<(), DbError> {
        let mut conn = self.pool().acquire().await?;
        let sql = if source_schema_exists(&mut conn).await? {
            "with recursive up(id, parent_id, kind, site_id, depth) as ( \
                 select id, parent_id, kind, site_id, 0 from nodes where id = $1 \
                 union all \
                 select n.id, n.parent_id, n.kind, n.site_id, up.depth + 1 \
                 from nodes n join up on n.id = up.parent_id \
                 where up.kind <> 'library' and up.depth < 10000 \
             ) insert into site_usage (site_id, used) \
             select site_id, $2 from up where depth = 0 \
               and not exists (select 1 from up join library_sources s on s.library_id = up.id) \
             on conflict (site_id) do update set used = site_usage.used + excluded.used"
        } else {
            "insert into site_usage (site_id, used) \
             select site_id, $2 from nodes where id = $1 \
             on conflict (site_id) do update set used = site_usage.used + excluded.used"
        };
        sqlx::query(sql)
            .bind(doc.0)
            .bind(column(bytes))
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    /// Moves the reservation of upload session `id` to `site`, where what it makes now goes
    /// (its file or folder was moved to another site meanwhile): refused (`Exceeded`), changing
    /// nothing and leaving the session open, when `site` has no room for its declared size.
    /// Both sites' usage rows are locked, by site id, before the session's row. Whether the
    /// session still exists.
    pub async fn move_upload(&self, id: Uuid, site: NodeId) -> Result<bool, QuotaError> {
        let before: Option<Uuid> =
            sqlx::query_scalar("select site_id from upload_sessions where id = $1")
                .bind(id)
                .fetch_optional(self.pool())
                .await?;
        let Some(before) = before.map(NodeId) else {
            return Ok(false);
        };
        if before == site {
            return Ok(true);
        }
        let mut tx = self.pool().begin().await?;
        lock_usage(&mut tx, &[before, site]).await?;
        let found: Option<(i64, bool)> = sqlx::query_as(
            "select size, external from upload_sessions where id = $1 and site_id = $2 for update",
        )
        .bind(id)
        .bind(before.0)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((size, external)) = found else {
            // Ended, or moved by another request meanwhile: that one has settled it.
            return Ok(self.upload_session(id).await?.is_some());
        };
        if external {
            // Nothing was reserved for it, so there is nothing to move or to find room for.
            sqlx::query("update upload_sessions set site_id = $2 where id = $1")
                .bind(id)
                .bind(site.0)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(true);
        }
        let there = locked_usage(&mut tx, site).await?;
        if !there.has_room(bytes_of(size)) {
            return Err(QuotaError::Exceeded);
        }
        change_reserved(&mut tx, before, -size).await?;
        change_reserved(&mut tx, site, size).await?;
        sqlx::query("update upload_sessions set site_id = $2 where id = $1")
            .bind(id)
            .bind(site.0)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Drops every reservation but those of the open upload sessions, which are set aside again:
    /// at a start, no save, upload or copy is under way.
    pub async fn reset_reservations(&self) -> Result<(), DbError> {
        sqlx::query(
            "update site_usage u set reserved = coalesce( \
                 (select sum(s.size) from upload_sessions s \
                  where s.site_id = u.site_id and not s.external), 0)",
        )
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Whether a flag asks for every site's usage to be rebuilt.
    pub async fn usage_rebuild_flagged(&self) -> Result<bool, DbError> {
        Ok(
            sqlx::query_scalar("select exists (select 1 from usage_flags)")
                .fetch_one(self.pool())
                .await?,
        )
    }

    /// Asks the next start to rebuild every site's usage: a change of usage could not be
    /// written.
    pub async fn flag_usage_rebuild(&self) -> Result<(), DbError> {
        sqlx::query("insert into usage_flags (name) values ($1) on conflict do nothing")
            .bind(USAGE_DIRTY)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The documents with a recorded version whose size is not known (recorded before sizes
    /// were kept), for the rebuild to read from Git.
    pub async fn revision_sizes_missing(&self) -> Result<Vec<DocId>, DbError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "select distinct document_id from revisions where size is null order by 1",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(ids.into_iter().map(DocId).collect())
    }

    /// Records the sizes of `doc`'s versions, `(revision, size)`, as Git describes them.
    pub async fn set_revision_sizes(
        &self,
        doc: DocId,
        sizes: &[(String, u64)],
    ) -> Result<(), DbError> {
        let mut tx = self.pool().begin().await?;
        for (revision, size) in sizes {
            sqlx::query("update revisions set size = $3 where document_id = $1 and revision = $2")
                .bind(doc.0)
                .bind(revision)
                .bind(column(*size))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Sets every site's usage to its ordinary document-version bytes plus the supplied bytes
    /// of every saved list-item version, in one transaction. Purged ordinary items and
    /// descendants of connected libraries are exempt, and an ordinary version whose size is
    /// not known counts nothing. With `complete` (every size was known), the flags asking for
    /// this are cleared.
    pub async fn rebuild_usage(
        &self,
        complete: bool,
        list_bytes: &HashMap<Uuid, i64>,
    ) -> Result<(), DbError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "insert into site_usage (site_id) select id from nodes \
             where kind = 'site' and purged_at is null order by id on conflict do nothing",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("select site_id from site_usage order by site_id for update")
            .fetch_all(&mut *tx)
            .await?;
        let sql = if source_schema_exists(&mut tx).await? {
            "with recursive source_nodes(id) as ( \
                 select library_id from library_sources \
                 union \
                 select n.id from nodes n join source_nodes s on n.parent_id = s.id \
             ) update site_usage u set used = coalesce( \
                 (select sum(r.size) from revisions r join nodes n on n.id = r.document_id \
                  where n.site_id = u.site_id and n.purged_at is null \
                    and not exists (select 1 from source_nodes s where s.id = n.id)), 0)"
        } else {
            "update site_usage u set used = coalesce( \
                 (select sum(r.size) from revisions r join nodes n on n.id = r.document_id \
                  where n.site_id = u.site_id and n.purged_at is null), 0)"
        };
        sqlx::query(sql).execute(&mut *tx).await?;
        for (site, bytes) in list_bytes {
            sqlx::query("update site_usage set used = used + $2 where site_id = $1")
                .bind(site)
                .bind(bytes)
                .execute(&mut *tx)
                .await?;
        }
        if complete {
            sqlx::query("delete from usage_flags where name in ($1, $2)")
                .bind(USAGE_UPGRADE)
                .bind(USAGE_DIRTY)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
