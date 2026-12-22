//! The change list DriveCraft sync reads (design 5.3). Triggers in the database write a row to
//! `node_changes` for every change to an item of a document library, numbered from one
//! sequence; the functions here read them and sweep the old ones.
//!
//! Only the newest row per node (and library) matters to a reader, so the sweeper drops rows a
//! newer row supersedes at any time, except an `access` row, which stays until a newer `access`
//! row replaces it: a reader whose window holds an access change and a later rename must still
//! learn that the access changed. Rows for deleted items, and for items that are purged, are
//! kept [`CHANGE_KEEP_DAYS`] days; when the sweeper drops one it raises the library's floor to
//! that row's number, and a bookmark below the floor can no longer be answered.

use collab_core::ids::{DocId, NodeId, UserId};
use sha2::{Digest, Sha256};
use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::events::{NewEvent, record};
use crate::tree::NodeKind;
use crate::{Db, DbError};

/// How many days the rows for deleted and purged items are kept.
pub const CHANGE_KEEP_DAYS: i64 = 30;

/// What happened to an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    /// The item was made.
    Created,
    /// The item got another name.
    Renamed,
    /// The item got another parent, in this library or from another one.
    Moved,
    /// The item went to the recycle bin.
    Deleted,
    /// The item came back from the recycle bin.
    Restored,
    /// A file got a new current revision.
    Revised,
    /// The item's own access changed (it is the scope node of the change).
    Access,
}

impl ChangeKind {
    /// The text `node_changes.what` stores.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeKind::Created => "created",
            ChangeKind::Renamed => "renamed",
            ChangeKind::Moved => "moved",
            ChangeKind::Deleted => "deleted",
            ChangeKind::Restored => "restored",
            ChangeKind::Revised => "revised",
            ChangeKind::Access => "access",
        }
    }

    /// The kind stored as `text`, if it is one.
    #[must_use]
    pub fn parse(text: &str) -> Option<ChangeKind> {
        match text {
            "created" => Some(ChangeKind::Created),
            "renamed" => Some(ChangeKind::Renamed),
            "moved" => Some(ChangeKind::Moved),
            "deleted" => Some(ChangeKind::Deleted),
            "restored" => Some(ChangeKind::Restored),
            "revised" => Some(ChangeKind::Revised),
            "access" => Some(ChangeKind::Access),
            _ => None,
        }
    }
}

/// One row of the change list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeRow {
    /// The change number, from one sequence for the whole server. It orders the changes of one
    /// node (and is a folder's version); it does not order changes of different nodes as
    /// readers see them: that is `xid`.
    pub seq: i64,
    /// The transaction that wrote the row, as the number readers' bookmarks are in.
    pub xid: i64,
    /// The library the change is in.
    pub library: NodeId,
    /// The item it happened to.
    pub node: NodeId,
    /// What happened.
    pub what: ChangeKind,
    /// When.
    pub at: OffsetDateTime,
    /// Whether the node's own access changed in the window the read covers (from where the
    /// read run began, not only this page), whatever its newest row says: an access change
    /// followed by a rename is still a reason to list the folder again.
    pub access: bool,
}

/// Where a read of the change list stands: a bookmark. Opaque to a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangePos {
    /// The transaction to read from (a horizon, see [`Db::latest_change`]).
    pub at: i64,
    /// Set in the middle of a transaction (a page ended inside it): the last change number
    /// served of transaction `at`; the next read goes on above it.
    pub seq: Option<i64>,
    /// The horizon the run of pages began at: access changes since it ask for a new listing.
    pub since: i64,
}

impl ChangePos {
    /// The bookmark that is exactly the horizon `at`.
    #[must_use]
    pub fn at_horizon(at: i64) -> ChangePos {
        ChangePos {
            at,
            seq: None,
            since: at,
        }
    }
}

impl From<i64> for ChangePos {
    fn from(at: i64) -> ChangePos {
        ChangePos::at_horizon(at)
    }
}

impl Db {
    /// The current horizon: the oldest transaction still open (or the next to start). Every
    /// change of a transaction below it is recorded and visible, so it is the bookmark a full
    /// listing of a library starts from: list, then read changes from it. The horizon is the
    /// same for every library; `library` is kept for the call's meaning.
    pub async fn latest_change(&self, _library: NodeId) -> Result<i64, DbError> {
        let horizon: i64 =
            sqlx::query_scalar("select pg_snapshot_xmin(pg_current_snapshot())::text::bigint")
                .fetch_one(self.pool())
                .await?;
        Ok(horizon)
    }

    /// The changes of `library` since the bookmark `after` (a horizon: see [`Db::latest_change`]),
    /// and the bookmark to read from next. The newest row of each node among the transactions
    /// from `after` up to the horizon of this call, lowest transaction first, then by change
    /// number; a transaction still open at the call is not read, so nothing is passed over.
    ///
    /// A page holds at most `limit` rows, even in the middle of one big transaction: the
    /// bookmark then names the transaction and the last change number served, and the next read
    /// goes on above it. A page of `limit` rows may therefore have more after it: read again
    /// from the returned bookmark. A shorter page reached the horizon, and the bookmark is the
    /// horizon.
    pub async fn changes_after(
        &self,
        library: NodeId,
        after: impl Into<ChangePos>,
        limit: u32,
    ) -> Result<(Vec<ChangeRow>, ChangePos), DbError> {
        let after: ChangePos = after.into();
        // One snapshot for the horizon and the rows, so no row below the horizon is missed.
        let mut tx = self.pool().begin().await?;
        sqlx::query("set transaction isolation level repeatable read")
            .execute(&mut *tx)
            .await?;
        let horizon: i64 =
            sqlx::query_scalar("select pg_snapshot_xmin(pg_current_snapshot())::text::bigint")
                .fetch_one(&mut *tx)
                .await?;
        // A page holds at least one row, or a `limit` of 0 would skip everything.
        let limit = limit.max(1);
        let rows = read_changes(&mut tx, library, after, horizon, i64::from(limit)).await?;
        let next = match rows.last() {
            Some(last) if rows.len() >= usize::try_from(limit).unwrap_or(usize::MAX) => ChangePos {
                at: last.xid,
                seq: Some(last.seq),
                since: after.since,
            },
            _ => ChangePos::at_horizon(horizon),
        };
        tx.commit().await?;
        Ok((rows, next))
    }
}

/// The newest rows of each node of `library` from the position `from` up to the horizon `to`
/// (transactions from `from.at`, and in `from.at` itself only change numbers above `from.seq`),
/// by transaction and change number, and whether the node's access changed since `from.since`.
async fn read_changes(
    tx: &mut sqlx::PgConnection,
    library: NodeId,
    from: ChangePos,
    to: i64,
    limit: i64,
) -> Result<Vec<ChangeRow>, DbError> {
    let rows = sqlx::query(
        "select c.seq, c.xid::text::bigint as xid, c.library_id, c.node_id, c.what, c.at, \
                exists (select 1 from node_changes a \
                        where a.node_id = c.node_id and a.library_id = c.library_id \
                          and a.what = 'access' \
                          and a.xid >= $5::bigint::text::xid8 \
                          and a.xid < $3::bigint::text::xid8) as access \
         from node_changes c \
         where c.library_id = $1 \
           and c.xid >= $2::bigint::text::xid8 and c.xid < $3::bigint::text::xid8 \
           and (c.xid > $2::bigint::text::xid8 or c.seq > $4) \
           and not exists (select 1 from node_changes n \
                           where n.node_id = c.node_id and n.library_id = c.library_id \
                             and n.xid < $3::bigint::text::xid8 \
                             and (n.xid > c.xid or (n.xid = c.xid and n.seq > c.seq))) \
         order by c.xid, c.seq limit $6",
    )
    .bind(library.0)
    .bind(from.at)
    .bind(to)
    .bind(from.seq.unwrap_or(-1))
    .bind(from.since)
    .bind(limit)
    .fetch_all(tx)
    .await?;
    {
        rows.iter()
            .map(|row| {
                let what: String = row.try_get("what")?;
                let what = ChangeKind::parse(&what)
                    .ok_or_else(|| DbError::new(format!("unknown change kind {what}")))?;
                Ok(ChangeRow {
                    seq: row.try_get("seq")?,
                    xid: row.try_get("xid")?,
                    library: NodeId(row.try_get("library_id")?),
                    node: NodeId(row.try_get("node_id")?),
                    what,
                    at: row.try_get("at")?,
                    access: row.try_get("access")?,
                })
            })
            .collect()
    }
}

impl Db {
    /// The library's floor: the lowest bookmark (horizon) that can still be answered. A bookmark
    /// below it must start again. 0 if the sweeper never dropped a row a bookmark could need.
    pub async fn change_floor(&self, library: NodeId) -> Result<i64, DbError> {
        let floor: Option<i64> =
            sqlx::query_scalar("select floor from change_floors where library_id = $1")
                .bind(library.0)
                .fetch_optional(self.pool())
                .await?;
        Ok(floor.unwrap_or(0))
    }

    /// Drops the rows no reader needs at `now`, and answers how many it dropped: first those a
    /// newer row of the same node and library supersedes; then the rows for deleted items, and
    /// for items that are purged, that are more than [`CHANGE_KEEP_DAYS`] days old, raising
    /// each library's floor to one past the highest transaction of a row dropped that way.
    pub async fn sweep_changes(&self, now: OffsetDateTime) -> Result<u64, DbError> {
        let mut tx = self.pool().begin().await?;
        let superseded = sqlx::query(
            "delete from node_changes c where exists ( \
                 select 1 from node_changes n \
                 where n.node_id = c.node_id and n.library_id = c.library_id \
                   and (n.xid > c.xid or (n.xid = c.xid and n.seq > c.seq)) \
                   and (c.what <> 'access' or n.what = 'access'))",
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let aged: i64 = sqlx::query_scalar(
            "with gone as ( \
                 delete from node_changes c \
                 where c.at < $1 \
                   and (c.what = 'deleted' \
                        or exists (select 1 from nodes n \
                                   where n.id = c.node_id and n.purged_at is not null)) \
                 returning c.library_id, c.xid::text::bigint as xid), \
             raised as ( \
                 insert into change_floors (library_id, floor) \
                 select library_id, max(xid) + 1 from gone group by library_id \
                 on conflict (library_id) do update \
                     set floor = greatest(change_floors.floor, excluded.floor) \
                 returning 1) \
             select count(*) from gone",
        )
        .bind(now - Duration::days(CHANGE_KEEP_DAYS))
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(superseded + u64::try_from(aged).unwrap_or(0))
    }
}

/// What an item of the change list is made of, as the database holds it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncNodeFacts {
    /// The node.
    pub id: NodeId,
    /// What it is.
    pub kind: NodeKind,
    /// Its parent; `None` for a site.
    pub parent: Option<NodeId>,
    /// Its name.
    pub name: String,
    /// Whether it has its own permissions (is a scope).
    pub unique_scope: bool,
    /// Whether it is in the recycle bin itself.
    pub deleted: bool,
    /// The library it is in now (itself, for a library); `None` outside any.
    pub library: Option<NodeId>,
    /// A file's current revision; `None` for a folder or a file never saved.
    pub revision: Option<String>,
    /// The checksum (lower-case hex) of that revision's content, from the content store; `None`
    /// for a folder, a file never saved, and a version saved before the store existed (its
    /// bytes are inline in Git, with no checksum kept).
    pub sha256: Option<String>,
    /// The size of that revision, if known.
    pub size: Option<i64>,
    /// When the current revision was made.
    pub revised_at: Option<OffsetDateTime>,
    /// When the content of that revision was last modified: the time its uploader sent, else
    /// `revised_at`.
    pub modified_at: Option<OffsetDateTime>,
    /// When the node was made.
    pub created_at: OffsetDateTime,
    /// The number of the newest change recorded for the node in the library it is in now.
    pub seq: Option<i64>,
    /// What the source holds of a file of a connected library, whose content ShareCraft keeps
    /// no revision of (D258 to D260); `None` for any other node.
    pub external: Option<ExternalFacts>,
}

/// A file of a connected library as its source and the write queue have it now. A queued write
/// is what a read answers (see `external::materialise`), so it wins over the source's item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalFacts {
    /// The revision a download of the file carries (`X-Version`).
    pub revision: Option<String>,
    /// The bytes of that revision.
    pub size: i64,
    /// When the source says the file last changed.
    pub modified_at: Option<OffsetDateTime>,
    /// The checksum of that revision, once the content store has it (never before a first
    /// read, D260).
    pub sha256: Option<String>,
    /// Why the source cannot supply the file now (the word the library page shows).
    pub unavailable: Option<String>,
}

impl Db {
    /// The current facts of the nodes `ids`, in one read. A node that is gone for good is left
    /// out. Whoever may see it is the caller's to check.
    pub async fn sync_node_facts(
        &self,
        ids: &[NodeId],
    ) -> Result<std::collections::HashMap<NodeId, SyncNodeFacts>, DbError> {
        let ids: Vec<Uuid> = ids.iter().map(|id| id.0).collect();
        let rows = sqlx::query(
            "select n.id, n.kind, n.parent_id, n.name, n.unique_scope, n.created_at, \
                    (n.deleted_at is not null) as deleted, node_library(n.id) as library, \
                    d.revision, r.size, d.revised_at, \
                    (select b.sha256 from blob_refs b \
                      where b.doc_id = n.id and b.revision = d.revision and not b.pending \
                      limit 1) as stored_sha, \
                    coalesce(m.modified_at, d.revised_at) as modified_at, \
                    (select c.seq from node_changes c \
                      where c.node_id = n.id and c.library_id = node_library(n.id) \
                      order by c.xid desc, c.seq desc limit 1) as seq, \
                    (i.node_id is not null or w.node_id is not null) as external, \
                    i.revision as item_revision, i.size as item_size, \
                    i.modified_at as item_modified, i.content_sha256 as item_sha, \
                    i.unavailable as item_unavailable, \
                    w.revision as write_revision, w.size as write_size, w.sha256 as write_sha \
             from nodes n left join documents d on d.id = n.id \
                  left join revisions r on r.revision = d.revision \
                  left join revision_modified m on m.document_id = n.id \
                       and m.revision = d.revision \
                  left join (source_items i join library_sources s on s.library_id = i.library_id \
                       and (s.kind in ('share', 's3', 'sharepoint') \
                            or (s.kind = 'github' and s.mode = 'read_write' \
                                and i.revision is not null and i.content_sha256 is not null))) \
                       on i.node_id = n.id \
                  left join source_writes w on w.node_id = n.id \
             where n.id = any($1) and n.purged_at is null",
        )
        .bind(&ids)
        .fetch_all(self.pool())
        .await?;
        let mut found = std::collections::HashMap::with_capacity(rows.len());
        for row in &rows {
            let kind: String = row.try_get("kind")?;
            let kind = NodeKind::parse(&kind)
                .ok_or_else(|| DbError::new(format!("unknown node kind {kind}")))?;
            let id = NodeId(row.try_get("id")?);
            let external = if row.try_get::<bool, _>("external")? {
                // A queued write is what is read; else the source's item.
                let write_revision: Option<String> = row.try_get("write_revision")?;
                let queued = write_revision.is_some();
                let size: Option<i64> = if queued {
                    row.try_get("write_size")?
                } else {
                    row.try_get("item_size")?
                };
                Some(ExternalFacts {
                    revision: if queued {
                        write_revision
                    } else {
                        row.try_get("item_revision")?
                    },
                    size: size.unwrap_or(0),
                    modified_at: row.try_get("item_modified")?,
                    sha256: if queued {
                        row.try_get("write_sha")?
                    } else {
                        row.try_get("item_sha")?
                    },
                    unavailable: row.try_get("item_unavailable")?,
                })
            } else {
                None
            };
            found.insert(
                id,
                SyncNodeFacts {
                    external,
                    id,
                    kind,
                    parent: row.try_get::<Option<Uuid>, _>("parent_id")?.map(NodeId),
                    name: row.try_get("name")?,
                    unique_scope: row.try_get("unique_scope")?,
                    deleted: row.try_get("deleted")?,
                    library: row.try_get::<Option<Uuid>, _>("library")?.map(NodeId),
                    revision: row.try_get("revision")?,
                    sha256: row.try_get("stored_sha")?,
                    size: row.try_get("size")?,
                    revised_at: row.try_get("revised_at")?,
                    modified_at: row.try_get("modified_at")?,
                    created_at: row.try_get("created_at")?,
                    seq: row.try_get("seq")?,
                },
            );
        }
        Ok(found)
    }
}

/// How many days after its last use a device key stops working (D249).
pub const DEVICE_KEY_DAYS: i64 = 90;
/// How many seconds a one-time code can be redeemed after it is made.
pub const DEVICE_CODE_SECONDS: i64 = 120;
/// What every device key starts with, so a person (or a secret scanner) can tell what it is.
pub const DEVICE_KEY_PREFIX: &str = "scd_";
/// What every one-time code starts with.
pub const DEVICE_CODE_PREFIX: &str = "scc_";
/// How many seconds a room pass is good for (D436).
pub const ROOM_PASS_SECONDS: i64 = 300;
/// What every room pass starts with.
pub const ROOM_PASS_PREFIX: &str = "rp_";
/// The longest device name kept, in characters.
const MAX_DEVICE_NAME: usize = 100;
/// The longest PKCE challenge or redirect accepted.
const MAX_TEXT: usize = 512;

/// One PC's key, as the person sees it. Never holds the key itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceKey {
    /// The key's id, which names it in lists and in `Remove`.
    pub id: Uuid,
    /// The person it signs in as.
    pub user: UserId,
    /// The PC's name, as the person saw it when allowing the PC.
    pub device: String,
    /// When the key was made.
    pub created_at: OffsetDateTime,
    /// When it was last used; `None` if never.
    pub last_used_at: Option<OffsetDateTime>,
}

/// What a room pass stands for: one document, one person, one PC, until it expires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomPass {
    /// The only document whose live room it opens.
    pub doc: DocId,
    /// The person it was issued to.
    pub user: UserId,
    /// The device key it was issued for.
    pub device_key: Uuid,
    /// When it stops working.
    pub expires_at: OffsetDateTime,
}

fn device_key_from_row(row: &sqlx::postgres::PgRow) -> Result<DeviceKey, sqlx::Error> {
    Ok(DeviceKey {
        id: row.try_get("id")?,
        user: UserId(row.try_get("user_id")?),
        device: row.try_get("device")?,
        created_at: row.try_get("created_at")?,
        last_used_at: row.try_get("last_used_at")?,
    })
}

/// `bytes` as base64url without padding.
fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let group = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        for k in 0..=chunk.len() {
            let index = usize::try_from((group >> (18 - 6 * k)) & 63).unwrap_or(0);
            out.push(char::from(ALPHABET.get(index).copied().unwrap_or(b'A')));
        }
    }
    out
}

/// The PKCE challenge (method S256) of `verifier`: `base64url(sha256(verifier))`.
#[must_use]
pub fn pkce_challenge(verifier: &str) -> String {
    base64url(&Sha256::digest(verifier.as_bytes()))
}

/// Whether two byte strings are equal, taking the same time whatever they hold.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// A fresh secret: `prefix` and 32 random bytes as base64url.
fn new_secret(prefix: &str) -> Result<String, DbError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| DbError::new(format!("no random bytes: {e}")))?;
    Ok(format!("{prefix}{}", base64url(&bytes)))
}

fn secret_hash(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

/// Whether `redirect` is an address DriveCraft listens on: `http://127.0.0.1` or `http://[::1]`,
/// with any port, and nothing that could make a browser go elsewhere (no user name, no
/// backslash, no space).
#[must_use]
pub fn is_loopback_redirect(redirect: &str) -> bool {
    let Some(rest) = redirect.strip_prefix("http://") else {
        return false;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if tail.contains(['\\', ' ']) || authority.contains('@') {
        return false;
    }
    let port = if let Some(port) = authority.strip_prefix("127.0.0.1") {
        port
    } else if let Some(port) = authority.strip_prefix("[::1]") {
        port
    } else {
        return false;
    };
    match port.strip_prefix(':') {
        None => port.is_empty(),
        Some(digits) => {
            !digits.is_empty()
                && digits.len() <= 5
                && digits.bytes().all(|b| b.is_ascii_digit())
                && digits
                    .parse::<u32>()
                    .is_ok_and(|n| (1..=65535).contains(&n))
        }
    }
}

impl Db {
    /// Makes a one-time code that lets the PC `device` of `user` ask for its key: valid
    /// [`DEVICE_CODE_SECONDS`] seconds, used once, only with the verifier whose S256 challenge is
    /// `challenge`. The code is answered here and kept only as a hash. `redirect` must be a
    /// loopback address ([`is_loopback_redirect`]; the page that asks checks it first and
    /// answers 400): any other is refused as a failure.
    pub async fn add_device_code(
        &self,
        user: UserId,
        device: &str,
        challenge: &str,
        redirect: &str,
    ) -> Result<String, DbError> {
        let device = device.trim();
        if device.is_empty()
            || device.chars().count() > MAX_DEVICE_NAME
            || challenge.is_empty()
            || challenge.len() > MAX_TEXT
            || redirect.len() > MAX_TEXT
            || !is_loopback_redirect(redirect)
        {
            return Err(DbError::new("not a device code request"));
        }
        let code = new_secret(DEVICE_CODE_PREFIX)?;
        let mut tx = self.pool().begin().await?;
        // Codes are good for two minutes; a day-old row is only clutter.
        sqlx::query("delete from device_codes where created_at < now() - interval '1 day'")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "insert into device_codes (code_hash, user_id, device, challenge, redirect) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(secret_hash(&code))
        .bind(user.0)
        .bind(device)
        .bind(challenge)
        .bind(redirect)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(code)
    }

    /// Spends `code` for a device key, if the code is unused, under two minutes old, and
    /// `verifier` is the one it was asked for with, and the account is enabled. The key is
    /// answered in clear here, once; only its hash is kept. Records `device.added`. A code that
    /// fails the verifier is spent too, so a wrong guess cannot be followed by another.
    pub async fn redeem_device_code(
        &self,
        code: &str,
        verifier: &str,
    ) -> Result<Option<(DeviceKey, String)>, DbError> {
        if !code.starts_with(DEVICE_CODE_PREFIX) || code.len() > MAX_TEXT {
            return Ok(None);
        }
        let mut tx = self.pool().begin().await?;
        let spent = sqlx::query(
            "update device_codes set used_at = now() \
             where code_hash = $1 and used_at is null \
               and created_at > now() - $2::int * interval '1 second' \
             returning user_id, device, challenge",
        )
        .bind(secret_hash(code))
        .bind(i32::try_from(DEVICE_CODE_SECONDS).unwrap_or(120))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(spent) = spent else {
            return Ok(None);
        };
        let user = UserId(spent.try_get("user_id")?);
        let device: String = spent.try_get("device")?;
        let challenge: String = spent.try_get("challenge")?;
        if !same_bytes(pkce_challenge(verifier).as_bytes(), challenge.as_bytes()) {
            tx.commit().await?;
            return Ok(None);
        }
        let key = new_secret(DEVICE_KEY_PREFIX)?;
        // Sharing the account's row lock makes a concurrent disable finish first (no key) or
        // wait, as a session's sign-in does.
        let made = sqlx::query(
            "insert into device_keys (id, user_id, key_hash, device, expires_at) \
             select $1::uuid, u.id, $2::bytea, $4::text, now() + make_interval(days => $5) \
             from users u where u.id = $3 and u.disabled_at is null for share of u \
             returning id, user_id, device, created_at, last_used_at",
        )
        .bind(Uuid::new_v4())
        .bind(secret_hash(&key))
        .bind(user.0)
        .bind(&device)
        .bind(i32::try_from(DEVICE_KEY_DAYS).unwrap_or(90))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(made) = made else {
            tx.commit().await?;
            return Ok(None);
        };
        let made = device_key_from_row(&made)?;
        record(
            &mut tx,
            NewEvent {
                kind: "device.added",
                actor: Some(user),
                subject: Some(user),
                document: None,
                node: None,
                detail: serde_json::json!({ "device": device }),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(Some((made, key)))
    }

    /// The key `key` as a caller, if it is a device key that is not removed and not expired at
    /// `now`, of an enabled account. Using it counts as use: it notes `now` as the last use and
    /// moves the expiry to [`DEVICE_KEY_DAYS`] days after `now`, but writes that at most once a
    /// minute per key (the key is checked on every call), so a PC calling many times a second
    /// does not write many times a second. A key of a disabled account is refused for as long
    /// as the account is disabled, and works again when it is enabled.
    pub async fn device_key(
        &self,
        key: &str,
        now: OffsetDateTime,
    ) -> Result<Option<DeviceKey>, DbError> {
        if !key.starts_with(DEVICE_KEY_PREFIX) || key.len() > MAX_TEXT {
            return Ok(None);
        }
        let row = sqlx::query(
            "with found as ( \
                 select k.id, k.user_id, k.device, k.created_at, k.last_used_at \
                 from device_keys k join users u on u.id = k.user_id \
                 where k.key_hash = $1 and k.removed_at is null \
                   and k.expires_at > $2::timestamptz and u.disabled_at is null), \
             touched as ( \
                 update device_keys \
                 set last_used_at = $2::timestamptz, \
                     expires_at = $2::timestamptz + make_interval(days => $3) \
                 where id in (select id from found \
                              where last_used_at is null \
                                 or last_used_at < $2::timestamptz - interval '1 minute') \
                 returning id) \
             select f.id, f.user_id, f.device, f.created_at, \
                    case when t.id is null then f.last_used_at else $2::timestamptz end \
                        as last_used_at \
             from found f left join touched t on t.id = f.id",
        )
        .bind(secret_hash(key))
        .bind(now)
        .bind(i32::try_from(DEVICE_KEY_DAYS).unwrap_or(90))
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(device_key_from_row).transpose()?)
    }

    /// Makes a room pass for the live room of `doc`, for `user` on the PC with the key
    /// `device_key`, good until [`ROOM_PASS_SECONDS`] seconds after `now`. The pass is answered
    /// here, once, and kept only as a hash. The caller has checked the person's access.
    pub async fn add_room_pass(
        &self,
        doc: DocId,
        user: UserId,
        device_key: Uuid,
        now: OffsetDateTime,
    ) -> Result<String, DbError> {
        let pass = new_secret(ROOM_PASS_PREFIX)?;
        sqlx::query("delete from room_passes where expires_at <= now()")
            .execute(self.pool())
            .await?;
        sqlx::query(
            "insert into room_passes (hash, doc, user_id, device_key, expires_at) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(secret_hash(&pass))
        .bind(doc.0)
        .bind(user.0)
        .bind(device_key)
        .bind(now + Duration::seconds(ROOM_PASS_SECONDS))
        .execute(self.pool())
        .await?;
        Ok(pass)
    }

    /// What `pass` stands for, if it is a room pass that has not expired at `now`, whose device
    /// key is still in use (not removed, not expired) and whose account is enabled. It does not
    /// check the person's access to the document.
    pub async fn room_pass(
        &self,
        pass: &str,
        now: OffsetDateTime,
    ) -> Result<Option<RoomPass>, DbError> {
        if !pass.starts_with(ROOM_PASS_PREFIX) || pass.len() > MAX_TEXT {
            return Ok(None);
        }
        let row = sqlx::query(
            "select p.doc, p.user_id, p.device_key, p.expires_at from room_passes p \
             join device_keys k on k.id = p.device_key and k.user_id = p.user_id \
             join users u on u.id = p.user_id \
             where p.hash = $1 and p.expires_at > $2::timestamptz and k.removed_at is null \
               and k.expires_at > $2::timestamptz and u.disabled_at is null",
        )
        .bind(secret_hash(pass))
        .bind(now)
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(RoomPass {
            doc: DocId(row.try_get("doc")?),
            user: UserId(row.try_get("user_id")?),
            device_key: row.try_get("device_key")?,
            expires_at: row.try_get("expires_at")?,
        }))
    }

    /// The key with the id `id` and when it expires, if it is not removed, not expired at `now`
    /// and of an enabled account. Unlike [`Db::device_key`], looking it up is not a use.
    pub async fn device_key_by_id(
        &self,
        id: Uuid,
        now: OffsetDateTime,
    ) -> Result<Option<(DeviceKey, OffsetDateTime)>, DbError> {
        let row = sqlx::query(
            "select k.id, k.user_id, k.device, k.created_at, k.last_used_at, k.expires_at \
             from device_keys k join users u on u.id = k.user_id \
             where k.id = $1 and k.removed_at is null and k.expires_at > $2::timestamptz \
               and u.disabled_at is null",
        )
        .bind(id)
        .bind(now)
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some((
            device_key_from_row(&row)?,
            row.try_get("expires_at")?,
        )))
    }

    /// The keys of `user` that are not removed and not expired, oldest first.
    pub async fn device_keys_of(&self, user: UserId) -> Result<Vec<DeviceKey>, DbError> {
        let rows = sqlx::query(
            "select id, user_id, device, created_at, last_used_at from device_keys \
             where user_id = $1 and removed_at is null and expires_at > now() \
             order by created_at, id",
        )
        .bind(user.0)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(device_key_from_row)
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// Removes the key `id` of `user`, so it is refused from now on; whether there was such a
    /// key still in use. Records `device.removed`.
    pub async fn remove_device_key(&self, user: UserId, id: Uuid) -> Result<bool, DbError> {
        self.remove_device_key_by(user, user, id).await
    }

    /// Like [`Db::remove_device_key`], for `actor` removing a key of `user`: an administrator
    /// removing someone's PC. The record names both.
    pub async fn remove_device_key_by(
        &self,
        actor: UserId,
        user: UserId,
        id: Uuid,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await?;
        let device: Option<String> = sqlx::query_scalar(
            "update device_keys set removed_at = now() \
             where id = $1 and user_id = $2 and removed_at is null returning device",
        )
        .bind(id)
        .bind(user.0)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(device) = device else {
            return Ok(false);
        };
        record(
            &mut tx,
            NewEvent {
                kind: "device.removed",
                actor: Some(actor),
                subject: Some(user),
                document: None,
                node: None,
                detail: serde_json::json!({ "device": device }),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The organisation groups `user` belongs to (the ones with a name, not a site's own
    /// groups), by name: id and name.
    pub async fn named_groups_of(&self, user: UserId) -> Result<Vec<(Uuid, String)>, DbError> {
        let rows = sqlx::query(
            "select g.id, g.name from group_members m join groups g on g.id = m.group_id \
             where m.user_id = $1 and g.name is not null order by lower(g.name), g.id",
        )
        .bind(user.0)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| Ok((row.try_get("id")?, row.try_get("name")?)))
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }
}

/// What DriveCraft is told about a document library besides its names (D258).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncLibraryFacts {
    /// `sharecraft` for an ordinary library, else the kind of source it is connected to:
    /// `github`, `share`, `s3` or `sharepoint`.
    pub kind: &'static str,
    /// Whether nothing can be written to it from here.
    pub read_only: bool,
    /// Whether its content is read from the source when asked for.
    pub on_demand: bool,
    /// The bytes its files hold.
    pub size: i64,
    /// How many files it holds.
    pub files: i64,
}

impl Db {
    /// Whether `library` is a live document library (not an image, template or asset library):
    /// the check of [`Db::sync_library_facts`] alone, without counting what it holds.
    pub async fn is_sync_library(&self, library: NodeId) -> Result<bool, DbError> {
        Ok(sqlx::query_scalar(
            "select exists (select 1 from nodes n left join libraries l on l.id = n.id \
                            where n.id = $1 and n.kind = 'library' and n.deleted_at is null \
                              and coalesce(l.kind, 'document') = 'document')",
        )
        .bind(library.0)
        .fetch_one(self.pool())
        .await?)
    }

    /// The facts of the library `library`, if it is a live document library (not an image,
    /// template or asset library, which are not synced); `None` otherwise.
    pub async fn sync_library_facts(
        &self,
        library: NodeId,
    ) -> Result<Option<SyncLibraryFacts>, DbError> {
        let row = sqlx::query(
            "select s.kind as source_kind, s.mode, s.files as source_files, \
                    s.bytes as source_bytes \
             from nodes n left join libraries l on l.id = n.id \
                  left join library_sources s on s.library_id = n.id \
             where n.id = $1 and n.kind = 'library' and n.deleted_at is null \
               and coalesce(l.kind, 'document') = 'document'",
        )
        .bind(library.0)
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let source: Option<String> = row.try_get("source_kind")?;
        let Some(source) = source else {
            let (files, size): (i64, i64) = sqlx::query_as(
                "with recursive down(id, kind) as ( \
                     select id, kind from nodes where parent_id = $1 and deleted_at is null \
                     union all \
                     select n.id, n.kind from nodes n join down d on n.parent_id = d.id \
                     where n.deleted_at is null) \
                 select count(*), coalesce(sum(r.size), 0)::bigint \
                 from down d join documents doc on doc.id = d.id \
                      left join revisions r on r.revision = doc.revision \
                 where d.kind = 'document'",
            )
            .bind(library.0)
            .fetch_one(self.pool())
            .await?;
            return Ok(Some(SyncLibraryFacts {
                kind: "sharecraft",
                read_only: false,
                on_demand: false,
                size,
                files,
            }));
        };
        let mode: String = row.try_get("mode")?;
        let kind = match source.as_str() {
            "github" => "github",
            "share" => "share",
            "s3" => "s3",
            "sharepoint" => "sharepoint",
            other => return Err(DbError::new(format!("unknown source kind {other}"))),
        };
        Ok(Some(SyncLibraryFacts {
            kind,
            read_only: mode != "read_write",
            // A share, a bucket and SharePoint are read when a file is asked for; a GitHub
            // library's files are held in the content store (see `external::materialise`).
            on_demand: matches!(kind, "share" | "s3" | "sharepoint"),
            size: row.try_get("source_bytes")?,
            files: row.try_get("source_files")?,
        }))
    }
}
