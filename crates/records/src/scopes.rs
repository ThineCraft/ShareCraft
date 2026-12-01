//! Inherited access on the content tree. A node either inherits or is a scope with its own
//! assignments; a person's access to a node is the union of the permissions of the roles of
//! every assignment naming them on the nearest scope at or above it. Breaking inheritance
//! copies the parent's assignments onto the node and restoring deletes them: neither touches
//! anything below the node, whatever lies there.
//!
//! One locking order for everyone: the node chain from the top down, then the groups involved
//! by id, then the roles involved by id; each row once, in the strongest
//! mode the transaction needs. A decision is worked out again once every lock is held.

use std::collections::HashMap;

use collab_core::ids::{DocId, GroupId, NodeId, UserId};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, Postgres, Row, Transaction};
use time::OffsetDateTime;

use crate::accounts::user_from_row;
use crate::documents::parse_editor;
use crate::events::{NewEvent, record};
use crate::explorer::{AssignmentView, assignments_on};
use crate::groups::{all_locked, groups_judged_by, is_link_group, lock_groups};
use crate::links::{LockedLink, link_groups_on, links_assigned_on, revoke_locked};
use crate::roles::{lock_roles, role_by_id};
use crate::tree::node_from_row;
use crate::{
    Access, AccessError, Db, DbError, Editor, Grant, Node, NodeKind, Perms, Principal, RoleDef,
    RoleRef,
};

/// How many times an access change reads and locks its chain before giving up because the
/// tree kept moving under it.
pub(crate) const LOCK_ATTEMPTS: usize = 10;

/// Every assignment with its role's name and permissions. Defines the CTE `assigned`.
macro_rules! assigned {
    () => {
        "assigned(node_id, principal_kind, principal_id, role_id, role_name, perms) as ( \
            select a.node_id, a.principal_kind, a.principal_id, r.id, r.name, r.perms \
            from assignments a join roles r on r.id = a.role_id)"
    };
}

/// Whether an assignment, read through its unqualified columns `principal_kind` and
/// `principal_id`, applies to the person `$who` (an SQL expression): it names them, or a group
/// they are a member of. The one rule for which assignments apply to a person; [`mine!`] is
/// built on it, and so is the explorer's preview of a restore, which asks it of many people.
macro_rules! applies_to {
    ($who:literal) => {
        concat!(
            "((principal_kind = 'user' and principal_id = ",
            $who,
            ") or (principal_kind = 'group' and principal_id in ( \
                select gm.group_id from group_members gm where gm.user_id = ",
            $who,
            ")))"
        )
    };
}
pub(crate) use applies_to;

/// "My assignments", the one place that says which assignments apply to a person: those naming
/// the person `$1` and those naming a group they are a member of (see [`applies_to!`]), each
/// with its role. Everything that works out a person's access reads it: the chain, reach,
/// sites, listings and the explorer. Defines the CTEs `assigned` and
/// `mine(node_id, role_id, role_name, perms)`.
macro_rules! mine {
    () => {
        concat!(
            assigned!(),
            ", mine(node_id, role_id, role_name, perms) as ( \
                select node_id, role_id, role_name, perms from assigned where ",
            applies_to!("$1"),
            ")"
        )
    };
}

/// The CTEs of [`mine!`], for a query to put after `with` (or `with recursive`).
pub(crate) const MINE: &str = mine!();

/// The nodes `$1` can reach through their assignments: every node at or above a scope where
/// one of their assignments (see [`mine!`]) is, leaving out scopes with a deleted node at or
/// above them. Starts from the person's own assignments, so its cost follows their number, not
/// the tree's size. Walks with `union`, so it ends even if the data held a cycle. Defines the
/// CTEs of [`mine!`] and `grants`, `up`, `live` and `reach`; a query puts it after
/// `with recursive`.
pub(crate) const REACH: &str = concat!(
    mine!(),
    ", grants(node_id) as ( \
        select distinct m.node_id from mine m \
        join users u on u.id = $1 and u.disabled_at is null \
        join nodes g on g.id = m.node_id and g.unique_scope), \
    up(origin, id, parent_id, deleted) as ( \
        select n.id, n.id, n.parent_id, n.deleted_at is not null \
        from grants join nodes n on n.id = grants.node_id \
        union \
        select up.origin, n.id, n.parent_id, n.deleted_at is not null \
        from up join nodes n on n.id = up.parent_id), \
    live(origin) as (select origin from up group by origin having not bool_or(deleted)), \
    reach(id) as (select distinct id from up where origin in (select origin from live))"
);

/// Of the nodes listed by `held(node_id)`, a CTE the query defines before this one (after
/// `with recursive`), those with a deleted node at or above them: the CTEs `held_up` and
/// `dead(origin)`. The same test as [`REACH`]'s `live`, the other way round: an assignment on
/// such a scope grants nothing, and it counts for nothing either (nothing in use, no manager
/// to keep). A scope found dead stays so unless what was deleted is restored from the recycle
/// bin, which brings its assignments back into force.
pub(crate) const DEAD: &str = "\
    held_up(origin, id, parent_id, deleted) as ( \
        select n.id, n.id, n.parent_id, n.deleted_at is not null \
        from nodes n where n.id in (select node_id from held) \
        union \
        select h.origin, n.id, n.parent_id, n.deleted_at is not null \
        from held_up h join nodes n on n.id = h.parent_id), \
    dead(origin) as (select origin from held_up group by origin having bool_or(deleted))";

/// Whose assignments on dead scopes [`remove_dead_assignments`] removes.
pub(crate) enum DeadOf<'a> {
    /// Every assignment of this role.
    Role(&'a str),
    /// Every assignment naming this group.
    Group(GroupId),
}

/// Deletes the assignments of `of` on scopes with a deleted node at or above them (see
/// [`DEAD`]), recording `access.revoked` by `actor` for each, its detail saying `reason`.
/// Returns how many it deleted. For deleting a role or group: such an assignment grants
/// nothing, but its row would still name what is being deleted.
pub(crate) async fn remove_dead_assignments(
    conn: &mut PgConnection,
    actor: UserId,
    of: DeadOf<'_>,
    reason: &str,
) -> Result<usize, sqlx::Error> {
    let which = match of {
        DeadOf::Role(_) => "a.role_id = $1::text",
        DeadOf::Group(_) => "a.principal_kind = 'group' and a.principal_id = $1::text::uuid",
    };
    let query = format!(
        "with recursive held(node_id) as (select a.node_id from assignments a where {which}), \
         {DEAD} \
         delete from assignments a using dead d join nodes n on n.id = d.origin \
         where a.node_id = d.origin and {which} \
         returning a.node_id, n.kind, a.principal_kind, a.principal_id, a.role_id"
    );
    let key = match of {
        DeadOf::Role(role) => role.to_owned(),
        DeadOf::Group(group) => group.0.to_string(),
    };
    let mut removed: Vec<(uuid::Uuid, String, String, uuid::Uuid, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(query))
            .bind(key)
            .fetch_all(&mut *conn)
            .await?;
    removed.sort();
    for (node, kind, principal_kind, principal_id, role) in &removed {
        let principal = if principal_kind == "group" {
            Principal::Group(GroupId(*principal_id))
        } else {
            Principal::User(UserId(*principal_id))
        };
        let subject = match principal {
            Principal::User(user) => Some(user),
            Principal::Group(_) => None,
        };
        record(
            conn,
            NewEvent {
                kind: "access.revoked",
                actor: Some(actor),
                subject,
                document: (kind == "document").then_some(DocId(*node)),
                node: Some(NodeId(*node)),
                detail: with_principal(principal, json!({ "role": role, "reason": reason })),
            },
        )
        .await?;
    }
    Ok(removed.len())
}

/// `node` ($2) and everything above it; each scope once per assignment of `$1`'s on it (see
/// [`mine!`]) with that assignment's role, or once with nulls if there is none; with, for a
/// site, whether it is archived (`site_archived`).
const CHAIN: &str = concat!(
    "with recursive ",
    mine!(),
    ", up(id, kind, parent_id, site_id, name, unique_scope, deleted, created_by, \
          created_at, purged) as ( \
        select id, kind, parent_id, site_id, name, unique_scope, deleted_at is not null, \
               created_by, created_at, purged_at is not null \
        from nodes where id = $2 \
        union \
        select n.id, n.kind, n.parent_id, n.site_id, n.name, n.unique_scope, \
               n.deleted_at is not null, n.created_by, n.created_at, n.purged_at is not null \
        from nodes n join up on n.id = up.parent_id) \
    select up.*, m.role_id, m.role_name, m.perms, \
           coalesce(s.archived_at is not null, false) as site_archived from up \
    left join mine m on m.node_id = up.id and up.unique_scope \
    left join sites s on s.id = up.id and up.kind = 'site'"
);

/// Whether the site `site` is archived. `false` for a site with no `sites` row, or a node that
/// is not a site.
pub(crate) async fn site_archived(
    conn: &mut PgConnection,
    site: NodeId,
) -> Result<bool, sqlx::Error> {
    let archived: Option<bool> =
        sqlx::query_scalar("select archived_at is not null from sites where id = $1")
            .bind(site.0)
            .fetch_optional(conn)
            .await?;
    Ok(archived.unwrap_or(false))
}

/// Whether the site of the node `node` is archived. `false` for an unknown node.
pub(crate) async fn node_site_archived(
    conn: &mut PgConnection,
    node: NodeId,
) -> Result<bool, sqlx::Error> {
    let archived: Option<bool> = sqlx::query_scalar(
        "select s.archived_at is not null from nodes n join sites s on s.id = n.site_id \
         where n.id = $1",
    )
    .bind(node.0)
    .fetch_optional(conn)
    .await?;
    Ok(archived.unwrap_or(false))
}

/// The archive's narrowing of one access decision: on a node of an archived site (`archived`)
/// every permission becomes `view`, for everyone, administrators included (see
/// [`Access::narrowed_by_archive`]); anywhere else `access` as it is. Applied after
/// [`access_step`], the administrator's shortcut included.
pub(crate) fn archive_step(access: Option<Access>, archived: bool) -> Option<Access> {
    if archived {
        access.map(Access::narrowed_by_archive)
    } else {
        access
    }
}

/// The access the person's assignments (see [`mine!`]) give on the node `n` of the enclosing
/// query when it is a scope, as the columns [`Access::from_aggregate`] reads.
pub(crate) const MINE_ON_N: &str = "\
    left join lateral ( \
        select bit_or(m.perms) as perms, \
               array_agg(m.role_id order by m.role_id) as role_ids, \
               array_agg(m.role_name order by m.role_id) as role_names \
        from mine m where m.node_id = n.id and n.unique_scope) g on true";

/// Every assignment with its role (see [`assigned!`]), after `with`.
pub(crate) const ASSIGNED: &str = assigned!();

/// The bit of `manage_access` in a `perms` column.
pub(crate) const MANAGE_ACCESS_BIT: i32 = 16;

/// The bit of `manage_site` in a `perms` column.
pub(crate) const MANAGE_SITE_BIT: i32 = 32;

pub(crate) const NODE_COLUMNS: &str = "n.id, n.kind, n.parent_id, n.site_id, n.name, n.unique_scope, \
     (n.deleted_at is not null) as deleted, n.created_by, n.created_at";

/// The order of a folder's children, exactly as `nodes_children` (migration 0006) indexes it:
/// folders (and libraries) before files, then by name ignoring case, then by id.
pub(crate) const CHILD_ORDER: &str =
    "(case when n.kind = 'document' then 1 else 0 end), lower(n.name), n.id";

/// The statement listing one page of `$2`'s children as `$1` sees them (`$3`: whether they are
/// an administrator; `$4`: whether they have access to `$2`), at most `$5` rows; with `after`,
/// only those after the cursor `($6, $7, $8)`, compared in [`CHILD_ORDER`], so that the page is
/// a range scan of the index from the cursor.
pub(crate) fn children_query(after: bool) -> String {
    let from_cursor = if after {
        format!("and ({CHILD_ORDER}) > ($6, lower($7), $8)")
    } else {
        String::new()
    };
    format!(
        "with recursive {REACH} \
         select {NODE_COLUMNS}, d.editor, coalesce(d.revised_at, si.modified_at) as revised_at, \
                (case when n.kind = 'document' then 1 else 0 end)::int2 as kind_rank, \
                g.perms, g.role_ids, g.role_names \
         from nodes n \
         {MINE_ON_N} \
         left join documents d on d.id = n.id and n.kind = 'document' \
         left join source_items si on si.node_id = n.id \
         where n.parent_id = $2 and n.deleted_at is null {from_cursor} \
           and ($3 \
                or (case when n.unique_scope then g.perms is not null else $4 end) \
                or n.id in (select id from reach)) \
         order by {CHILD_ORDER} \
         limit $5"
    )
}

/// What a folder's children are listed by. Whatever it is, folders (and libraries) come first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortBy {
    /// By name ignoring case, then by id.
    #[default]
    Name,
    /// By when the child was last changed; a child with no time goes last either way. Ties
    /// go by name, A to Z.
    Modified,
    /// By the words of the list's Type column (`Folder`, `PDF`, `PNG image`; see
    /// [`TYPE_LABEL`]), ignoring case. Ties go by name, A to Z.
    Type,
}

/// The order of a listing of children: what by, and which way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChildSort {
    pub by: SortBy,
    #[serde(default)]
    pub descending: bool,
}

impl ChildSort {
    /// By name, A to Z: the order of the `nodes_children` index.
    pub const NAME: ChildSort = ChildSort {
        by: SortBy::Name,
        descending: false,
    };

    /// Whether this is [`ChildSort::NAME`].
    #[must_use]
    pub fn is_name(&self) -> bool {
        *self == ChildSort::NAME
    }
}

/// The extension of a child's name, lower case without its dot ('' for none), as `x.ext`: the
/// text after the last dot, when that dot is neither the first nor the last character.
const EXTENSION: &str = "cross join lateral (select lower(coalesce(substring(n.name from '^.+\\.([^.]+)$'), '')) as ext) x";

/// The kinds of file known by their extension, in the order they are tried, with the Type
/// column's words for each (lower case) and whether the extension is named too (`png image`).
/// The same as `web/files.js`.
const KINDS_BY_EXTENSION: [(&str, bool, &[&str]); 9] = [
    (
        "image",
        true,
        &[
            "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "tif", "tiff", "ico", "heic",
            "heif", "avif",
        ],
    ),
    (
        "audio",
        true,
        &[
            "mp3", "wav", "ogg", "oga", "flac", "m4a", "aac", "opus", "wma", "aif", "aiff", "mid",
            "midi",
        ],
    ),
    (
        "video",
        true,
        &[
            "mp4", "webm", "mov", "mkv", "avi", "m4v", "wmv", "mpg", "mpeg", "ogv", "3gp",
        ],
    ),
    (
        "archive",
        true,
        &[
            "zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "cab", "iso",
        ],
    ),
    ("document", false, &["docx", "doc", "odt", "rtf"]),
    ("spreadsheet", false, &["xlsx", "xls", "ods", "csv", "tsv"]),
    ("pdf", false, &["pdf"]),
    (
        "3d model",
        false,
        &["stl", "step", "stp", "3mf", "obj", "iges", "igs"],
    ),
    (
        "text",
        false,
        &[
            "txt", "md", "markdown", "log", "json", "xml", "yaml", "yml", "toml", "ini",
        ],
    ),
];

/// The editors that decide a file's type whatever its name, and the type's words.
const KINDS_BY_EDITOR: [(&str, &str); 5] = [
    ("text", "text"),
    ("wordcraft", "document"),
    ("gridcraft", "spreadsheet"),
    ("pdfcraft", "pdf"),
    ("solidcraft", "3d model"),
];

/// The SQL of the Type column's words for the child `n` (its file `d`, its extension `x.ext`),
/// lower case: `library`, `folder`, `spreadsheet`, `png image`, `bin file`. The same words as
/// `typeLabel` in `web/files.js`.
fn type_label_sql() -> String {
    use std::fmt::Write as _;
    // With its extension when it has a short one: `png image`; else the kind alone.
    let named = |word: &str| {
        format!(
            "(case when length(x.ext) between 1 and 5 then x.ext || ' {word}' else '{word}' end)"
        )
    };
    let mut sql = String::from(
        "case when n.kind = 'library' then 'library' when n.kind = 'folder' then 'folder' ",
    );
    for (editor, word) in KINDS_BY_EDITOR {
        let _ = write!(sql, "when d.editor = '{editor}' then '{word}' ");
    }
    for (word, with_extension, endings) in KINDS_BY_EXTENSION {
        let list = endings
            .iter()
            .map(|ending| format!("'{ending}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let label = if with_extension {
            named(word)
        } else {
            format!("'{word}'")
        };
        let _ = write!(sql, "when x.ext in ({list}) then {label} ");
    }
    let _ = write!(sql, "else {} end", named("file"));
    sql
}

/// The SQL of the Type column's words, lower case, as [`SortBy::Type`] orders them.
pub static TYPE_LABEL: std::sync::LazyLock<String> = std::sync::LazyLock::new(type_label_sql);

/// What a key of a sorted listing is compared with in the cursor.
#[derive(Clone, Copy)]
enum CursorPart {
    KindRank,
    Name,
    Id,
    Missing,
    At,
    Label,
}

/// One key of a sorted listing: its SQL, whether it runs high to low, and its cursor part.
type SortKey = (&'static str, bool, CursorPart);

const KIND_RANK: &str = "(case when n.kind = 'document' then 1 else 0 end)";

/// The keys of `sort`, most significant first. Every key is never null, so that the order is
/// total and a cursor can be compared with it.
fn sort_keys(sort: ChildSort) -> Vec<SortKey> {
    let down = sort.descending;
    match sort.by {
        SortBy::Name => vec![
            (KIND_RANK, false, CursorPart::KindRank),
            ("lower(n.name)", down, CursorPart::Name),
            ("n.id", down, CursorPart::Id),
        ],
        SortBy::Modified => vec![
            (KIND_RANK, false, CursorPart::KindRank),
            ("m.missing", false, CursorPart::Missing),
            ("m.micros", down, CursorPart::At),
            ("lower(n.name)", false, CursorPart::Name),
            ("n.id", false, CursorPart::Id),
        ],
        SortBy::Type => vec![
            (KIND_RANK, false, CursorPart::KindRank),
            ("t.label", down, CursorPart::Label),
            ("lower(n.name)", false, CursorPart::Name),
            ("n.id", false, CursorPart::Id),
        ],
    }
}

/// `keys` compared with the cursor, whose parts are bound from `$first` on in their order:
/// true for a row after the cursor.
fn after_cursor(keys: &[SortKey], first: usize) -> String {
    let mut condition = String::new();
    for (at, (expr, down, part)) in keys.iter().enumerate().rev() {
        let param = match part {
            CursorPart::Name => format!("lower(${})", first + at),
            _ => format!("${}", first + at),
        };
        let beyond = format!("{expr} {} {param}", if *down { "<" } else { ">" });
        condition = if condition.is_empty() {
            beyond
        } else {
            format!("({beyond} or ({expr} = {param} and {condition}))")
        };
    }
    condition
}

/// The statement listing one page of `$2`'s children in `sort` (not [`ChildSort::NAME`], which
/// [`children_query`] lists from the index), as [`children_query`] does: the same parameters
/// to `$5`, then with `after` the cursor's parts from `$6` (see [`sort_keys`]). Each row also
/// has its `sort_missing`, `sort_micros` and `sort_label`, from which the cursor is made.
pub(crate) fn sorted_children_query(sort: ChildSort, after: bool) -> String {
    let keys = sort_keys(sort);
    let from_cursor = if after {
        format!("and {}", after_cursor(&keys, 6))
    } else {
        String::new()
    };
    let order = keys
        .iter()
        .map(|(expr, down, _)| format!("{expr}{}", if *down { " desc" } else { "" }))
        .collect::<Vec<_>>()
        .join(", ");
    let label = &*TYPE_LABEL;
    format!(
        "with recursive {REACH} \
         select {NODE_COLUMNS}, d.editor, m.at as revised_at, \
                {KIND_RANK}::int2 as kind_rank, \
                m.missing as sort_missing, m.micros as sort_micros, t.label as sort_label, \
                g.perms, g.role_ids, g.role_names \
         from nodes n \
         {MINE_ON_N} \
         left join documents d on d.id = n.id and n.kind = 'document' \
         left join source_items si on si.node_id = n.id \
         cross join lateral (select coalesce(d.revised_at, si.modified_at) as at) a \
         cross join lateral (select a.at, (a.at is null)::int4 as missing, \
                coalesce((extract(epoch from a.at) * 1000000)::int8, 0) as micros) m \
         {EXTENSION} \
         cross join lateral (select {label} as label) t \
         where n.parent_id = $2 and n.deleted_at is null {from_cursor} \
           and ($3 \
                or (case when n.unique_scope then g.perms is not null else $4 end) \
                or n.id in (select id from reach)) \
         order by {order} \
         limit $5"
    )
}

/// Binds the parts of `cursor` that the keys of `sort` compare, in their order.
fn bind_cursor<'q>(
    mut statement: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    sort: ChildSort,
    cursor: &'q Cursor,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    for (_, _, part) in sort_keys(sort) {
        statement = match part {
            CursorPart::KindRank => statement.bind(i32::from(cursor.kind_rank)),
            CursorPart::Name => statement.bind(cursor.name.as_str()),
            CursorPart::Id => statement.bind(cursor.id.0),
            CursorPart::Missing => statement.bind(i32::from(cursor.at.is_none())),
            CursorPart::At => statement.bind(cursor.at.unwrap_or(0)),
            CursorPart::Label => statement.bind(cursor.label.as_deref().unwrap_or("")),
        };
    }
    statement
}

#[cfg(feature = "test-support")]
impl Db {
    /// The plan PostgreSQL chooses for the page of `parent`'s children after `after`, as
    /// [`Db::children`] asks for it for `user` with access to `parent` (`admin`: whether they
    /// are an administrator), one plan line per line. For tests of the listing's index.
    pub async fn explain_children_page(
        &self,
        user: UserId,
        parent: NodeId,
        admin: bool,
        after: &Cursor,
        limit: u32,
    ) -> Result<String, DbError> {
        let query = format!("explain {}", children_query(true));
        let lines: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
            .bind(user.0)
            .bind(parent.0)
            .bind(admin)
            .bind(true)
            .bind(i64::from(limit) + 1)
            .bind(i32::from(after.kind_rank))
            .bind(after.name.as_str())
            .bind(after.id.0)
            .fetch_all(self.pool())
            .await?;
        Ok(lines.join("\n"))
    }
}

/// One step of a breadcrumb: a node from a site down, with the person's access to it (`None`
/// where they have only limited access: access somewhere below).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crumb {
    pub id: NodeId,
    pub kind: NodeKind,
    pub name: String,
    pub role: Option<Access>,
}

/// A child in a listing, with the person's access to it (`None` for limited access) and, for a
/// file, its editor and when it was last saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub node: Node,
    pub role: Option<Access>,
    pub editor: Option<Editor>,
    pub revised_at: Option<OffsetDateTime>,
}

/// Where a page of children ended: the listing continues after this child. Children are
/// ordered folders (and libraries) before files, then in the cursor's `sort` (by name ignoring
/// case, then by id, unless it says otherwise).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// 0 for anything but a file, 1 for a file.
    pub kind_rank: i16,
    pub name: String,
    pub id: NodeId,
    /// The order the listing is in.
    #[serde(default, skip_serializing_if = "ChildSort::is_name")]
    pub sort: ChildSort,
    /// By modified: the child's time in microseconds since 1970; `None` when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    /// By type: the child's Type words, lower case (see [`TYPE_LABEL`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl Cursor {
    /// The cursor after a child of a listing by name, A to Z.
    #[must_use]
    pub fn by_name(kind_rank: i16, name: String, id: NodeId) -> Cursor {
        Cursor {
            kind_rank,
            name,
            id,
            sort: ChildSort::NAME,
            at: None,
            label: None,
        }
    }
}

/// Who has access to a node and where it comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeAccess {
    /// Whether the node takes its access from a scope above it.
    pub inherits: bool,
    /// The scope that decides access to the node: the node itself unless it inherits.
    pub source: Crumb,
    /// The people's assignments on `source`, by name.
    pub grants: Vec<Grant>,
    /// Every assignment on `source`, to people and groups, by the principal's name, as the
    /// caller may see it: a group they may not see by its id only.
    pub assignments: Vec<AssignmentView>,
}

/// One node of a chain from a site down, with someone's access to it.
#[derive(Clone, Debug)]
pub(crate) struct Link {
    pub(crate) node: Node,
    pub(crate) role: Option<Access>,
}

/// Whether an account may have any access, and whether it is an administrator.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    Nobody,
    Member,
    Admin,
}

impl Standing {
    /// The standing of an account that is (`is_admin`) an administrator or not, and
    /// (`enabled`) enabled or disabled.
    pub(crate) fn of(is_admin: bool, enabled: bool) -> Standing {
        match (is_admin, enabled) {
            (_, false) => Standing::Nobody,
            (true, true) => Standing::Admin,
            (false, true) => Standing::Member,
        }
    }
}

pub(crate) async fn standing(
    conn: &mut PgConnection,
    user: UserId,
) -> Result<Standing, sqlx::Error> {
    let row: Option<(bool, bool)> =
        sqlx::query_as("select is_admin, disabled_at is null from users where id = $1")
            .bind(user.0)
            .fetch_optional(conn)
            .await?;
    Ok(row.map_or(Standing::Nobody, |(admin, enabled)| {
        Standing::of(admin, enabled)
    }))
}

/// The one rule for a person's access to a node, given their `standing`: on a scope (`scope`),
/// every permission for an administrator, nothing for a disabled account, and otherwise `own`,
/// what their assignments on it give (see [`mine!`]); on any other node, `above`, their access
/// to the node above it. [`chain`] walks it from the site down; the explorer walks it from the
/// node it starts at.
pub(crate) fn access_step(
    standing: Standing,
    scope: bool,
    own: Option<Access>,
    above: Option<Access>,
) -> Option<Access> {
    match standing {
        Standing::Nobody => None,
        Standing::Admin => Some(Access::administrator()),
        Standing::Member if scope => own,
        Standing::Member => above,
    }
}

/// The chain from the site down to `node`, with `user`'s access to each node. `None` for a
/// disabled or unknown account, or when the node is missing, has a deleted node at or above
/// it, or does not lead up to a site (as a cycle would not).
///
/// This is the one place access is decided: an enabled administrator has every permission
/// everywhere; otherwise a scope gives the union of the person's assignments on it (see
/// [`mine!`]), and any other node the access of the node above. On an archived site every
/// permission so worked out, an administrator's included, is narrowed to `view` (see
/// [`archive_step`]).
pub(crate) async fn chain(
    conn: &mut PgConnection,
    user: UserId,
    node: NodeId,
) -> Result<Option<Vec<Link>>, sqlx::Error> {
    chain_with(conn, user, node, false).await
}

/// [`chain`], or with `as_if_live` the chain as it would be if `node` and everything deleted
/// above it were live again (see [`Db::access_as_if_live`]): deleted nodes are walked through,
/// and below a purged folder everything between `node` and its library is passed over, as a
/// restore would put `node` at the top of its library. If what is passed over held a scope of
/// its own, only people with `manage_site` on the site have access (`None` for anyone else), so
/// the library's permissions never show an item that a narrower scope hid. `None` for a purged
/// `node` either way.
pub(crate) async fn chain_with(
    conn: &mut PgConnection,
    user: UserId,
    node: NodeId,
    as_if_live: bool,
) -> Result<Option<Vec<Link>>, sqlx::Error> {
    let standing = standing(conn, user).await?;
    if standing == Standing::Nobody {
        return Ok(None);
    }
    let rows = sqlx::query(CHAIN)
        .bind(user.0)
        .bind(node.0)
        .fetch_all(&mut *conn)
        .await?;
    let mut by_id: HashMap<NodeId, (Node, Vec<(RoleRef, Perms)>)> =
        HashMap::with_capacity(rows.len());
    let mut purged = std::collections::HashSet::new();
    let mut archived = false;
    for row in &rows {
        let found = node_from_row(row)?;
        if row.try_get::<bool, _>("purged")? {
            purged.insert(found.id);
        }
        if found.kind == NodeKind::Site && row.try_get::<bool, _>("site_archived")? {
            archived = true;
        }
        let given = match row.try_get::<Option<String>, _>("role_id")? {
            Some(id) => Some((
                RoleRef {
                    id,
                    name: row.try_get("role_name")?,
                },
                Perms::from_column(row.try_get("perms")?)?,
            )),
            None => None,
        };
        by_id
            .entry(found.id)
            .or_insert_with(|| (found, Vec::new()))
            .1
            .extend(given);
    }
    if purged.contains(&node) {
        return Ok(None);
    }
    let mut upward = Vec::with_capacity(by_id.len());
    let mut next = Some(node);
    while let Some(id) = next {
        // Taking each node out means a cycle finds its start gone and ends here.
        let Some((found, given)) = by_id.remove(&id) else {
            return Ok(None);
        };
        // A deleted site is in no recycle bin: nothing in it is reached as if live.
        if found.deleted && (!as_if_live || found.kind == NodeKind::Site) {
            return Ok(None);
        }
        next = found.parent;
        upward.push((found, given));
    }
    // Below a purged folder, the node is judged where a restore would put it: at the top of
    // its library, passing over everything between. If what is passed over held permissions
    // of its own, the library's could show the node to people that hid it from: then only
    // the site's managers, who see every name in its bin, have access to it.
    let mut needs_manager = false;
    // `node` itself is not purged (see above), so the highest purged node is above it.
    if let Some(highest) = upward.iter().rposition(|(n, _)| purged.contains(&n.id)) {
        let after = highest.saturating_add(1);
        let Some(library) = upward
            .iter()
            .skip(after)
            .position(|(n, _)| n.kind == NodeKind::Library)
            .map(|at| at.saturating_add(after))
        else {
            return Ok(None);
        };
        let passed: Vec<_> = upward.drain(1..library).collect();
        needs_manager = passed.iter().any(|(n, _)| n.unique_scope);
    }
    if upward.last().map(|(top, _)| top.kind) != Some(NodeKind::Site) {
        return Ok(None);
    }
    let mut role = None;
    let mut links: Vec<Link> = upward
        .into_iter()
        .rev()
        .map(|(node, given)| {
            role = access_step(
                standing,
                node.unique_scope,
                Access::union_of(given),
                role.take(),
            );
            Link {
                node,
                role: role.clone(),
            }
        })
        .collect();
    if needs_manager {
        let manages = links
            .first()
            .and_then(|site| site.role.as_ref())
            .is_some_and(|access| access.perms.contains(Perms::MANAGE_SITE));
        if !manages {
            return Ok(None);
        }
    }
    // After every other rule, the administrator's shortcut included.
    if archived {
        for link in &mut links {
            link.role = archive_step(link.role.take(), true);
        }
    }
    Ok(Some(links))
}

/// What `user` may do with `node`, on `conn`.
pub(crate) async fn access_in(
    conn: &mut PgConnection,
    user: UserId,
    node: NodeId,
) -> Result<Option<Access>, sqlx::Error> {
    access_with(conn, user, node, false).await
}

/// [`access_in`], or with `as_if_live` what `user` could do with `node` if it were live (see
/// [`Db::access_as_if_live`]).
pub(crate) async fn access_with(
    conn: &mut PgConnection,
    user: UserId,
    node: NodeId,
    as_if_live: bool,
) -> Result<Option<Access>, sqlx::Error> {
    Ok(chain_with(conn, user, node, as_if_live)
        .await?
        .and_then(|mut links| links.pop().and_then(|link| link.role)))
}

/// Whether `node` is at or above a live scope where `user` has an assignment.
async fn in_reach(
    conn: &mut PgConnection,
    user: UserId,
    node: NodeId,
) -> Result<bool, sqlx::Error> {
    let query = format!("with recursive {REACH} select exists (select 1 from reach where id = $2)");
    sqlx::query_scalar(sqlx::AssertSqlSafe(query))
        .bind(user.0)
        .bind(node.0)
        .fetch_one(conn)
        .await
}

/// [`Db::path`], on `conn`.
pub(crate) async fn path_in(
    conn: &mut PgConnection,
    user: UserId,
    node: NodeId,
) -> Result<Option<Vec<Crumb>>, sqlx::Error> {
    let Some(links) = chain(conn, user, node).await? else {
        return Ok(None);
    };
    let has_access = links.last().and_then(|link| link.role.as_ref()).is_some();
    if !has_access && !in_reach(conn, user, node).await? {
        return Ok(None);
    }
    Ok(Some(links.iter().map(crumb).collect()))
}

/// The index in `links` of the nearest scope at or above the last node; with `above`, strictly
/// above it. The last node itself when there is none (a site has nothing above).
pub(crate) fn source_index(links: &[Link], above: bool) -> usize {
    let last = links.len().saturating_sub(1);
    let searched = if above {
        links.get(..last).unwrap_or_default()
    } else {
        links
    };
    searched
        .iter()
        .rposition(|link| link.node.unique_scope)
        .unwrap_or(last)
}

/// The nodes from the source scope down to the node, as an access change locks them, with
/// whether each is a scope.
pub(crate) fn segment(links: &[Link], above: bool) -> Vec<(NodeId, bool)> {
    links
        .get(source_index(links, above)..)
        .unwrap_or_default()
        .iter()
        .map(|link| (link.node.id, link.node.unique_scope))
        .collect()
}

/// The ids of the roles that give the access in `links`: what a decision on them is judged by.
pub(crate) fn judged_roles(links: &[Link]) -> impl Iterator<Item = String> + '_ {
    links
        .iter()
        .filter_map(|link| link.role.as_ref())
        .flat_map(|access| access.roles.iter().map(|role| role.id.clone()))
}

/// `NotFound` unless the chain exists and its person has access to the last node, `Forbidden`
/// unless that access includes `manage_access` (`Archived` on an archived site, where nobody
/// holds it). For changing access.
pub(crate) fn manager(links: Option<Vec<Link>>) -> Result<Vec<Link>, AccessError> {
    let links = links.ok_or(AccessError::NotFound)?;
    match links.last().and_then(|link| link.role.as_ref()) {
        None => Err(AccessError::NotFound),
        Some(access) if access.can_manage_access() => Ok(links),
        Some(access) => Err(access.refusal()),
    }
}

/// [`manager`] for seeing access rather than changing it: on an archived site, the
/// `manage_access` the person would hold were it not archived is enough, so the people who
/// managed it still read who has access, its links and its requests.
pub(crate) fn reading_manager(links: Option<Vec<Link>>) -> Result<Vec<Link>, AccessError> {
    let links = links.ok_or(AccessError::NotFound)?;
    match links.last().and_then(|link| link.role.as_ref()) {
        None => Err(AccessError::NotFound),
        Some(access) if access.ignoring_archive().contains(Perms::MANAGE_ACCESS) => Ok(links),
        Some(_) => Err(AccessError::Forbidden),
    }
}

/// The event's document: a file's node is its document.
pub(crate) fn document_of(node: &Node) -> Option<DocId> {
    (node.kind == NodeKind::Document).then_some(DocId(node.id.0))
}

pub(crate) fn crumb(link: &Link) -> Crumb {
    Crumb {
        id: link.node.id,
        kind: link.node.kind,
        name: link.node.name.clone(),
        role: link.role.clone(),
    }
}

/// Makes `node` a scope with a copy of the assignments of `source`, and records it. Writes one
/// row per copied assignment, the node's row and one event, whatever lies below the node.
pub(crate) async fn break_locked(
    tx: &mut PgConnection,
    actor: UserId,
    node: &Node,
    source: NodeId,
) -> Result<(), sqlx::Error> {
    let copied = sqlx::query(
        "insert into assignments \
             (node_id, principal_kind, principal_id, role_id, granted_by, granted_at) \
         select $1, principal_kind, principal_id, role_id, granted_by, granted_at \
         from assignments where node_id = $2",
    )
    .bind(node.id.0)
    .bind(source.0)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query("update nodes set unique_scope = true where id = $1")
        .bind(node.id.0)
        .execute(&mut *tx)
        .await?;
    record(
        tx,
        NewEvent {
            kind: "inheritance.broken",
            actor: Some(actor),
            subject: None,
            document: document_of(node),
            node: Some(node.id),
            detail: json!({ "from": source.0, "copied": copied }),
        },
    )
    .await
}

/// The role `principal`'s assignment on scope `node` gives, with its permissions, if any.
pub(crate) async fn assignment_on(
    conn: &mut PgConnection,
    node: NodeId,
    principal: Principal,
) -> Result<Option<(RoleRef, Perms)>, sqlx::Error> {
    let query = format!(
        "with {ASSIGNED} select role_id, role_name, perms from assigned \
         where node_id = $1 and principal_kind = $2 and principal_id = $3"
    );
    let row: Option<(String, String, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(query))
        .bind(node.0)
        .bind(principal.kind())
        .bind(principal.id())
        .fetch_optional(conn)
        .await?;
    row.map(|(id, name, perms)| Ok((RoleRef { id, name }, Perms::from_column(perms)?)))
        .transpose()
}

/// How many assignments on scope `node` give a role with `manage_access`. Deliberately reads
/// `assigned!` (every principal's assignments on the scope), not `mine!` (one person's): the
/// rule is that a scope keeps a managing assignment, whoever holds it, so extending "my
/// assignments" to groups must not change this count.
async fn managers_on(conn: &mut PgConnection, node: NodeId) -> Result<i64, sqlx::Error> {
    let query = format!(
        "with {ASSIGNED} select count(*) from assigned \
         where node_id = $1 and perms & {MANAGE_ACCESS_BIT} <> 0"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(query))
        .bind(node.0)
        .fetch_one(conn)
        .await
}

/// How many scopes hold an assignment of the role `role` and no other assignment whose role
/// has `manage_access`: the scopes that would be left without a manager if `role` lost it.
/// Like [`managers_on`] it reads `assigned!`, per scope; its cost follows the role's
/// assignments, not the tree's size. Scopes with a deleted node at or above them (see
/// [`DEAD`]) are left out: nobody manages anything there.
pub(crate) async fn scopes_managed_only_by(
    conn: &mut PgConnection,
    role: &str,
) -> Result<i64, sqlx::Error> {
    let query = format!(
        "with recursive {ASSIGNED}, \
         held(node_id) as (select distinct node_id from assigned where role_id = $1), {DEAD} \
         select count(*) from held \
         where held.node_id not in (select origin from dead) \
           and not exists (select 1 from assigned other \
                           where other.node_id = held.node_id and other.role_id <> $1 \
                             and other.perms & {MANAGE_ACCESS_BIT} <> 0)"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(query))
        .bind(role)
        .fetch_one(conn)
        .await
}

/// `detail` with the group the assignment names, if it names one.
pub(crate) fn with_principal(
    principal: Principal,
    mut detail: serde_json::Value,
) -> serde_json::Value {
    if let (Principal::Group(group), Some(map)) = (principal, detail.as_object_mut()) {
        map.insert("group".to_owned(), json!(group.0));
    }
    detail
}

impl Db {
    /// What `user` may do with `node`: the one access decision. `None` for a disabled or
    /// unknown account, a missing node, or one with a deleted node at or above it; every
    /// permission (shown as Owner) for an enabled administrator; otherwise the union of the
    /// person's assignments on the nearest scope at or above the node, if any.
    pub async fn effective_access(
        &self,
        user: UserId,
        node: NodeId,
    ) -> Result<Option<Access>, DbError> {
        let mut conn = self.pool().acquire().await?;
        Ok(access_in(&mut conn, user, node).await?)
    }

    /// Whether the site `site` is archived: read-only for everyone until it is reactivated.
    /// `false` for a node that is not a site, or an unknown one.
    pub async fn site_archived(&self, site: NodeId) -> Result<bool, DbError> {
        let mut conn = self.pool().acquire().await?;
        Ok(site_archived(&mut conn, site).await?)
    }

    /// Whether the site of the node `node` is archived. `false` for an unknown node.
    pub async fn node_site_archived(&self, node: NodeId) -> Result<bool, DbError> {
        let mut conn = self.pool().acquire().await?;
        Ok(node_site_archived(&mut conn, node).await?)
    }

    /// Whether `user` may manage access somewhere: an enabled administrator, or an enabled
    /// account with `manage_access` on some live node. A disabled or unknown account may not.
    pub async fn manages_access_anywhere(&self, user: UserId) -> Result<bool, DbError> {
        let mut conn = self.pool().acquire().await?;
        match standing(&mut conn, user).await? {
            Standing::Nobody => return Ok(false),
            Standing::Admin => return Ok(true),
            Standing::Member => {}
        }
        let query = format!(
            "with recursive {REACH} \
             select exists (select 1 from mine m \
                            where m.perms & {MANAGE_ACCESS_BIT} <> 0 \
                              and m.node_id in (select origin from live))"
        );
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(query))
            .bind(user.0)
            .fetch_one(&mut *conn)
            .await?)
    }

    /// The breadcrumb from the site down to `node`, with `user`'s access to each step. `None`
    /// unless the person has access to the node or limited access to it (access somewhere
    /// below it).
    pub async fn path(&self, user: UserId, node: NodeId) -> Result<Option<Vec<Crumb>>, DbError> {
        let mut conn = self.pool().acquire().await?;
        Ok(path_in(&mut conn, user, node).await?)
    }

    /// The sites `user` can see, by name: those they have access to, and those where they have
    /// access only somewhere below (`None`, limited access). On an archived site the access is
    /// narrowed to `view`, as the one access decision narrows it.
    pub async fn sites_for(&self, user: UserId) -> Result<Vec<(Node, Option<Access>)>, DbError> {
        let mut conn = self.pool().acquire().await?;
        let admin = match standing(&mut conn, user).await? {
            Standing::Nobody => return Ok(Vec::new()),
            Standing::Member => false,
            Standing::Admin => true,
        };
        let query = format!(
            "with recursive {REACH} \
             select {NODE_COLUMNS}, g.perms, g.role_ids, g.role_names, \
                    coalesce(s.archived_at is not null, false) as site_archived \
             from nodes n {MINE_ON_N} \
             left join sites s on s.id = n.id \
             where n.parent_id is null and n.deleted_at is null \
               and ($2 or g.perms is not null or n.id in (select id from reach)) \
             order by lower(n.name), n.id"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(user.0)
            .bind(admin)
            .fetch_all(&mut *conn)
            .await?;
        rows.iter()
            .map(|row| {
                let access = if admin {
                    Some(Access::administrator())
                } else {
                    Access::from_aggregate(row)?
                };
                let access = archive_step(access, row.try_get("site_archived")?);
                Ok((node_from_row(row)?, access))
            })
            .collect::<Result<_, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// One page of the undeleted children of `parent` that `user` can see, after `after`, at
    /// most `limit` (at least one), and where the next page starts if there is one. `None` if
    /// the person can reach neither the parent nor anything below it.
    ///
    /// With access to the parent, every child that inherits is shown with that access, and a
    /// child that is a scope is shown if the person has access to it or below it. With limited
    /// access to the parent, only the children that lead to something the person can reach.
    pub async fn children(
        &self,
        user: UserId,
        parent: NodeId,
        after: Option<&Cursor>,
        limit: u32,
    ) -> Result<Option<(Vec<Listed>, Option<Cursor>)>, DbError> {
        self.sorted_children(user, parent, ChildSort::NAME, after, limit)
            .await
    }

    /// [`Db::children`] in `sort`: one page of them, folders (and libraries) first, after
    /// `after` (a cursor of a page in the same `sort`).
    pub async fn sorted_children(
        &self,
        user: UserId,
        parent: NodeId,
        sort: ChildSort,
        after: Option<&Cursor>,
        limit: u32,
    ) -> Result<Option<(Vec<Listed>, Option<Cursor>)>, DbError> {
        let mut conn = self.pool().acquire().await?;
        let Some(mut links) = chain(&mut conn, user, parent).await? else {
            return Ok(None);
        };
        let archived = match links.first() {
            Some(site) => site_archived(&mut conn, site.node.id).await?,
            None => false,
        };
        let parent_access = links.pop().and_then(|link| link.role);
        if parent_access.is_none() && !in_reach(&mut conn, user, parent).await? {
            return Ok(None);
        }
        // `chain` already refused a disabled or unknown account.
        let admin = standing(&mut conn, user).await? == Standing::Admin;
        let limit = limit.max(1);
        // The first page and the later ones are separate statements, so that a later page is a
        // range scan of `nodes_children` from the cursor rather than a filter from the start.
        let rows = match after {
            _ if !sort.is_name() => {
                let query = sorted_children_query(sort, after.is_some());
                let mut statement = sqlx::query(sqlx::AssertSqlSafe(query))
                    .bind(user.0)
                    .bind(parent.0)
                    .bind(admin)
                    .bind(parent_access.is_some())
                    .bind(i64::from(limit) + 1);
                if let Some(cursor) = after {
                    statement = bind_cursor(statement, sort, cursor);
                }
                statement.fetch_all(&mut *conn).await?
            }
            None => {
                sqlx::query(sqlx::AssertSqlSafe(children_query(false)))
                    .bind(user.0)
                    .bind(parent.0)
                    .bind(admin)
                    .bind(parent_access.is_some())
                    .bind(i64::from(limit) + 1)
                    .fetch_all(&mut *conn)
                    .await?
            }
            Some(cursor) => {
                sqlx::query(sqlx::AssertSqlSafe(children_query(true)))
                    .bind(user.0)
                    .bind(parent.0)
                    .bind(admin)
                    .bind(parent_access.is_some())
                    .bind(i64::from(limit) + 1)
                    .bind(i32::from(cursor.kind_rank))
                    .bind(cursor.name.as_str())
                    .bind(cursor.id.0)
                    .fetch_all(&mut *conn)
                    .await?
            }
        };
        let mut listed = Vec::with_capacity(rows.len());
        let mut cursors = Vec::with_capacity(rows.len());
        for row in &rows {
            let node = node_from_row(row)?;
            let mut cursor = Cursor::by_name(
                row.try_get::<i16, _>("kind_rank")?,
                node.name.clone(),
                node.id,
            );
            if !sort.is_name() {
                cursor.sort = sort;
                if row.try_get::<i32, _>("sort_missing")? == 0 {
                    cursor.at = Some(row.try_get("sort_micros")?);
                }
                if sort.by == SortBy::Type {
                    cursor.label = Some(row.try_get("sort_label")?);
                }
            }
            cursors.push(cursor);
            let role = if admin {
                archive_step(Some(Access::administrator()), archived)
            } else if node.unique_scope {
                archive_step(Access::from_aggregate(row)?, archived)
            } else {
                parent_access.clone()
            };
            let editor = row
                .try_get::<Option<String>, _>("editor")?
                .as_deref()
                .map(parse_editor)
                .transpose()?;
            listed.push(Listed {
                node,
                role,
                editor,
                revised_at: row.try_get("revised_at")?,
            });
        }
        let page = usize::try_from(limit).unwrap_or(usize::MAX);
        let next = if listed.len() > page {
            listed.truncate(page);
            cursors.truncate(page);
            cursors.pop()
        } else {
            None
        };
        Ok(Some((listed, next)))
    }

    /// Who has access to `node` and where it comes from. `actor` must manage access to it.
    pub async fn access(&self, actor: UserId, node: NodeId) -> Result<NodeAccess, AccessError> {
        let mut conn = self.pool().acquire().await?;
        let links = reading_manager(chain(&mut conn, actor, node).await?)?;
        let source = links
            .get(source_index(&links, false))
            .ok_or(AccessError::NotFound)?;
        let inherits = links.last().is_some_and(|link| !link.node.unique_scope);
        let grants = grants_on(&mut conn, source.node.id).await?;
        let assignments = assignments_on(&mut conn, actor, &[source.node.id])
            .await?
            .remove(&source.node.id)
            .unwrap_or_default();
        Ok(NodeAccess {
            inherits,
            source: crumb(source),
            grants,
            assignments,
        })
    }

    /// Gives `principal` the role `role` (a role id) on `node`, or removes their assignment
    /// when it is `None`. `actor` must manage access to the node, and may only give a role
    /// whose permissions they hold there themselves (`BeyondYourAccess`; an administrator holds
    /// every permission). `NoSuchUser` or `NoSuchGroup` for an unknown principal, `NoSuchRole`
    /// for an unknown role. If the node inherits, inheritance is first broken in the same
    /// transaction, unless the change would leave the principal's assignment as it is. A change
    /// that would leave the scope with no assignment whose role includes `manage_access` is
    /// refused (`LastManager`). Returns the role of the principal's assignment on the scope
    /// deciding the node, before and after.
    ///
    /// Judged with the chain from the source scope down to the node locked, then the roles
    /// involved, so concurrent changes take turns, a manager removed by an earlier change gets
    /// `NotFound`, and the last manager of a scope cannot be removed by two calls at once.
    pub async fn set_node_access(
        &self,
        actor: UserId,
        node: NodeId,
        principal: Principal,
        role: Option<&str>,
    ) -> Result<(Option<RoleRef>, Option<RoleRef>), AccessError> {
        // Cheap early refusal so that people with no access never wait for a lock. Not
        // authoritative: the check under the locks is.
        {
            let mut conn = self.pool().acquire().await?;
            manager(chain(&mut conn, actor, node).await?)?;
        }
        let group = match principal {
            Principal::Group(group) => Some(group),
            Principal::User(_) => None,
        };
        // A link's group is changed only by the link code. Its purpose never changes, so the
        // answer read before the locks holds.
        if let Some(group) = group {
            let mut conn = self.pool().acquire().await?;
            if is_link_group(&mut conn, group).await? {
                return Err(AccessError::LinkGroup);
            }
        }
        let (mut tx, links, _) = self
            .lock_chain(actor, node, false, role, group, false)
            .await?;
        let changed = assign_locked(&mut tx, actor, node, links, principal, role).await?;
        tx.commit().await?;
        Ok(changed)
    }

    /// Makes `node` a scope of its own, starting with a copy of the assignments it inherited.
    /// `actor` must manage access to it. `false` if the node already is a scope (a site always
    /// is). Nothing below the node is read or written.
    pub async fn break_inheritance(
        &self,
        actor: UserId,
        node: NodeId,
    ) -> Result<bool, AccessError> {
        {
            let mut conn = self.pool().acquire().await?;
            manager(chain(&mut conn, actor, node).await?)?;
        }
        let (mut tx, links, _) = self
            .lock_chain(actor, node, false, None, None, false)
            .await?;
        let links = manager(Some(links))?;
        let (Some(target), Some(source)) = (links.last(), links.get(source_index(&links, false)))
        else {
            return Err(AccessError::NotFound);
        };
        if target.node.unique_scope {
            return Ok(false);
        }
        break_locked(&mut tx, actor, &target.node, source.node.id).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Makes `node` inherit again, deleting its own assignments. `actor` must manage access to
    /// the node and to the scope above it (`Forbidden` otherwise), so nobody restores
    /// themselves out of access by accident. `false` if the node already inherits; `IsSite`
    /// for a site. Nothing below the node is read or written, except that a sharing link whose
    /// group loses its last assignment here is revoked with it (reason `inheritance restored`).
    pub async fn restore_inheritance(
        &self,
        actor: UserId,
        node: NodeId,
    ) -> Result<bool, AccessError> {
        {
            let mut conn = self.pool().acquire().await?;
            manager(chain(&mut conn, actor, node).await?)?;
        }
        let (mut tx, links, assigned_links) =
            self.lock_chain(actor, node, true, None, None, true).await?;
        let links = manager(Some(links))?;
        let Some(target) = links.last() else {
            return Err(AccessError::NotFound);
        };
        if target.node.kind == NodeKind::Site {
            return Err(AccessError::IsSite);
        }
        if !target.node.unique_scope {
            return Ok(false);
        }
        let parent_manages = links
            .len()
            .checked_sub(2)
            .and_then(|i| links.get(i))
            .and_then(|link| link.role.as_ref())
            .is_some_and(Access::can_manage_access);
        if !parent_manages {
            return Err(target
                .role
                .as_ref()
                .map_or(AccessError::Forbidden, Access::refusal));
        }
        let removed: i64 =
            sqlx::query_scalar("select count(*) from assignments where node_id = $1")
                .bind(node.0)
                .fetch_one(&mut *tx)
                .await?;
        // A link whose group is assigned here and nowhere else would grant nothing once this
        // assignment goes: it is revoked with it. Its row and group are locked already.
        for link in &assigned_links {
            let elsewhere: bool = sqlx::query_scalar(
                "select exists (select 1 from assignments \
                 where principal_kind = 'group' and principal_id = $1 and node_id <> $2)",
            )
            .bind(link.group.0)
            .bind(node.0)
            .fetch_one(&mut *tx)
            .await?;
            if !elsewhere {
                revoke_locked(&mut tx, Some(actor), link.id, "inheritance restored").await?;
            }
        }
        sqlx::query("delete from assignments where node_id = $1")
            .bind(node.0)
            .execute(&mut *tx)
            .await?;
        sqlx::query("update nodes set unique_scope = false where id = $1")
            .bind(node.0)
            .execute(&mut *tx)
            .await?;
        record(
            &mut tx,
            NewEvent {
                kind: "inheritance.restored",
                actor: Some(actor),
                subject: None,
                document: document_of(&target.node),
                node: Some(node),
                detail: json!({ "removed": removed }),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Everyone with an assignment on the scope that decides access to `node`: of their own, or
    /// through a group they are a member of.
    pub async fn scope_users(&self, node: NodeId) -> Result<Vec<UserId>, DbError> {
        let users: Vec<uuid::Uuid> = sqlx::query_scalar(
            "with recursive up(id, parent_id, unique_scope) as ( \
                 select id, parent_id, unique_scope from nodes where id = $1 \
                 union \
                 select n.id, n.parent_id, n.unique_scope from nodes n \
                 join up on n.id = up.parent_id where not up.unique_scope \
             ) select a.principal_id from up join assignments a on a.node_id = up.id \
               where up.unique_scope and a.principal_kind = 'user' \
               union \
               select m.user_id from up join assignments a on a.node_id = up.id \
               join group_members m \
                 on a.principal_kind = 'group' and m.group_id = a.principal_id \
               where up.unique_scope order by 1",
        )
        .bind(node.0)
        .fetch_all(self.pool())
        .await?;
        Ok(users.into_iter().map(UserId).collect())
    }

    /// Opens a transaction and locks, in the one locking order, the chain from `node`'s source
    /// scope down to `node` (top-down: `node` `FOR UPDATE`, the rest `FOR SHARE`); then, with
    /// `revoking`, the rows of the live links whose group is assigned on `node`, by id and
    /// `FOR UPDATE`; then, by id, the groups involved: `FOR SHARE` those with an assignment on a
    /// scope of that chain that `actor` is a member of, the link groups assigned on the source
    /// scope (breaking inheritance copies their assignments, which revoking a link deletes), and
    /// `group` if given, and `FOR UPDATE` the groups of the links locked; then, by id and
    /// `FOR SHARE`, the roles involved: those giving `actor` access along the chain, those of
    /// the assignments on the source scope, and `role` if given. With `above`, the source is
    /// the nearest scope strictly above `node` (restoring is judged there). Reads the chain
    /// again once everything is locked, and starts over if it changed meanwhile, so the chain
    /// returned, as `actor` sees it, holds until the transaction ends, and so do the links
    /// returned (a revoke that held one first has marked it revoked meanwhile, which
    /// [`revoke_locked`] checks). The chain is a handful of rows, whatever lies below.
    pub(crate) async fn lock_chain(
        &self,
        actor: UserId,
        node: NodeId,
        above: bool,
        role: Option<&str>,
        group: Option<GroupId>,
        revoking: bool,
    ) -> Result<(Transaction<'static, Postgres>, Vec<Link>, Vec<LockedLink>), AccessError> {
        for _ in 0..LOCK_ATTEMPTS {
            let mut tx = self.pool().begin().await?;
            if let Some(seen) = lock_segment(&mut tx, actor, node, above, true).await? {
                let wanted = segment(&seen, above);
                let scopes = scopes_of(&wanted);
                let doomed = if revoking {
                    links_assigned_on(&mut tx, node, true).await?
                } else {
                    Vec::new()
                };
                let source = wanted.first().map_or(node, |(id, _)| *id);
                let judged = groups_judged_by(&mut tx, actor, &scopes).await?;
                let copied = link_groups_on(&mut tx, source).await?;
                let shared: Vec<GroupId> = judged
                    .iter()
                    .copied()
                    .chain(group)
                    .chain(copied.iter().copied())
                    .collect();
                lock_groups(
                    &mut tx,
                    shared.iter().copied(),
                    doomed.iter().map(|link| link.group),
                )
                .await?;
                let on_source: Vec<String> = sqlx::query_scalar(
                    "select distinct role_id from assignments where node_id = $1",
                )
                .bind(source.0)
                .fetch_all(&mut *tx)
                .await?;
                let involved: Vec<String> = judged_roles(&seen)
                    .chain(on_source)
                    .chain(role.map(str::to_owned))
                    .collect();
                lock_roles(&mut tx, involved).await?;
                // Worked out again now that every lock is held.
                let now = chain(&mut tx, actor, node)
                    .await?
                    .ok_or(AccessError::NotFound)?;
                let now_judged = groups_judged_by(&mut tx, actor, &scopes).await?;
                let now_copied = link_groups_on(&mut tx, source).await?;
                let links_held = if revoking {
                    let now_doomed = links_assigned_on(&mut tx, node, false).await?;
                    now_doomed.iter().all(|link| doomed.contains(link))
                } else {
                    true
                };
                if segment(&now, above) == wanted
                    && all_locked(&now_judged, &judged)
                    && all_locked(&now_copied, &shared)
                    && links_held
                {
                    return Ok((tx, now, doomed));
                }
            }
            tx.rollback().await?;
        }
        Err(DbError::new("the tree kept changing while access was being changed").into())
    }
}

/// The part of [`Db::set_node_access`] after its locks: gives `principal` the role `role` on
/// `node` (or removes their assignment), judged by `links`, `actor`'s locked chain to `node`,
/// on `tx`, which the caller commits. `NotFound` or `Forbidden` unless `actor` manages access
/// there; the other refusals as [`Db::set_node_access`] answers them.
pub(crate) async fn assign_locked(
    tx: &mut PgConnection,
    actor: UserId,
    node: NodeId,
    links: Vec<Link>,
    principal: Principal,
    role: Option<&str>,
) -> Result<(Option<RoleRef>, Option<RoleRef>), AccessError> {
    let links = manager(Some(links))?;
    match principal {
        Principal::User(user) => {
            let exists: Option<bool> = sqlx::query_scalar("select true from users where id = $1")
                .bind(user.0)
                .fetch_optional(&mut *tx)
                .await?;
            if exists.is_none() {
                return Err(AccessError::NoSuchUser);
            }
        }
        // Locked `FOR SHARE` by `lock_chain`, so it cannot be deleted before the commit.
        Principal::Group(group) => {
            let purpose: Option<Option<String>> =
                sqlx::query_scalar("select purpose from groups where id = $1")
                    .bind(group.0)
                    .fetch_optional(&mut *tx)
                    .await?;
            match purpose {
                None => return Err(AccessError::NoSuchGroup),
                Some(Some(purpose)) if purpose == "link" => {
                    return Err(AccessError::LinkGroup);
                }
                Some(_) => {}
            }
        }
    }
    let new = match role {
        Some(id) => Some(
            role_by_id(&mut *tx, id)
                .await?
                .ok_or(AccessError::NoSuchRole)?,
        ),
        None => None,
    };
    let (Some(target), Some(source)) = (links.last(), links.get(source_index(&links, false)))
    else {
        return Err(AccessError::NotFound);
    };
    if let (Some(new), Some(held)) = (&new, &target.role)
        && !held.perms.contains(new.perms)
    {
        return Err(AccessError::BeyondYourAccess);
    }
    let current = assignment_on(&mut *tx, source.node.id, principal).await?;
    let before = current.as_ref().map(|(role, _)| role.clone());
    let after = new.as_ref().map(RoleDef::role_ref);
    if before.as_ref().map(|r| &r.id) == after.as_ref().map(|r| &r.id) {
        return Ok((before.clone(), before));
    }
    if !target.node.unique_scope {
        break_locked(&mut *tx, actor, &target.node, source.node.id).await?;
    }
    let was_manager = current
        .as_ref()
        .is_some_and(|(_, perms)| perms.contains(Perms::MANAGE_ACCESS));
    let stays_manager = new
        .as_ref()
        .is_some_and(|r| r.perms.contains(Perms::MANAGE_ACCESS));
    if was_manager && !stays_manager && managers_on(&mut *tx, node).await? <= 1 {
        return Err(AccessError::LastManager);
    }
    let (kind, detail) = match (&before, &after) {
        (None, Some(new)) => {
            sqlx::query(
                "insert into assignments \
                     (node_id, principal_kind, principal_id, role_id, granted_by) \
                 values ($1, $2, $3, $4, $5)",
            )
            .bind(node.0)
            .bind(principal.kind())
            .bind(principal.id())
            .bind(&new.id)
            .bind(actor.0)
            .execute(&mut *tx)
            .await?;
            ("access.granted", json!({ "role": new.id }))
        }
        (Some(old), Some(new)) => {
            sqlx::query(
                "update assignments set role_id = $4, granted_by = $5, granted_at = now() \
                 where node_id = $1 and principal_kind = $2 and principal_id = $3",
            )
            .bind(node.0)
            .bind(principal.kind())
            .bind(principal.id())
            .bind(&new.id)
            .bind(actor.0)
            .execute(&mut *tx)
            .await?;
            ("access.changed", json!({ "from": old.id, "to": new.id }))
        }
        (Some(old), None) => {
            sqlx::query(
                "delete from assignments \
                 where node_id = $1 and principal_kind = $2 and principal_id = $3",
            )
            .bind(node.0)
            .bind(principal.kind())
            .bind(principal.id())
            .execute(&mut *tx)
            .await?;
            ("access.revoked", json!({ "role": old.id }))
        }
        (None, None) => return Ok((None, None)),
    };
    let subject = match principal {
        Principal::User(user) => Some(user),
        Principal::Group(_) => None,
    };
    record(
        &mut *tx,
        NewEvent {
            kind,
            actor: Some(actor),
            subject,
            document: document_of(&target.node),
            node: Some(node),
            detail: with_principal(principal, detail),
        },
    )
    .await?;
    Ok((before, after))
}

/// How far up a walk for [`lock_top_down`] goes before it stops: deeper than any real tree,
/// and an end for a walk that the data turned into a cycle.
pub(crate) const MAX_DEPTH: i32 = 10_000;

/// Locks the existing nodes among `ids`, each once, in the one order for locking several nodes
/// that are not one chain: by site, then ancestors before descendants (by depth from the
/// site), then by id; `FOR UPDATE` when `write`, `FOR SHARE` otherwise. Ids that are not nodes
/// are passed over. A chain locked from the top down is in this order too, so two transactions
/// locking any of the same nodes this way, or one this way and one along a chain, never hold
/// them in opposite orders. A tree change writing several rows (a move to another site
/// rewrites a whole subtree, parents first but otherwise in any order) locks them this way
/// before writing, and so does a membership change judged on several scopes.
pub(crate) async fn lock_top_down(
    conn: &mut PgConnection,
    ids: &[NodeId],
    write: bool,
) -> Result<(), sqlx::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    let ids: Vec<uuid::Uuid> = ids.iter().map(|id| id.0).collect();
    let query = format!(
        "with recursive up(origin, id, parent_id, depth) as ( \
             select n.id, n.id, n.parent_id, 0 from nodes n where n.id = any($1) \
             union all \
             select up.origin, n.id, n.parent_id, up.depth + 1 \
             from up join nodes n on n.id = up.parent_id where up.depth < {MAX_DEPTH}) \
         select o.id from (select origin as id, max(depth) as depth from up group by origin) o \
         join nodes n on n.id = o.id order by n.site_id, o.depth, o.id"
    );
    let ordered: Vec<uuid::Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
    let statement = if write {
        "select id from nodes where id = $1 for update"
    } else {
        "select id from nodes where id = $1 for share"
    };
    for id in ordered {
        sqlx::query(statement).bind(id).execute(&mut *conn).await?;
    }
    Ok(())
}

/// The scopes among the nodes of a segment.
pub(crate) fn scopes_of(segment: &[(NodeId, bool)]) -> Vec<NodeId> {
    segment
        .iter()
        .filter(|(_, scope)| *scope)
        .map(|(id, _)| *id)
        .collect()
}

/// Locks, on `conn`, the chain from `node`'s source scope down to `node`, top-down: `node`
/// `FOR UPDATE` when `write` (`FOR SHARE` otherwise), the rest `FOR SHARE`. With `above`, the
/// source is the nearest scope strictly above `node`. Reads the chain again under the locks
/// and returns it, as `actor` sees it; `None` if it changed meanwhile, when the caller starts
/// over in a new transaction. `NotFound` if `node` does not lead up to a site for `actor`.
/// Everyone locks ancestors before descendants, so these locks cannot deadlock one another.
/// Groups and roles are not locked here: the caller locks them once every chain it needs is
/// locked.
pub(crate) async fn lock_segment(
    conn: &mut PgConnection,
    actor: UserId,
    node: NodeId,
    above: bool,
    write: bool,
) -> Result<Option<Vec<Link>>, AccessError> {
    lock_segment_with(conn, actor, node, above, write, false).await
}

/// [`lock_segment`], or with `as_if_live` along the chain as it would be if `node` were live
/// (see [`chain_with`]).
pub(crate) async fn lock_segment_with(
    conn: &mut PgConnection,
    actor: UserId,
    node: NodeId,
    above: bool,
    write: bool,
    as_if_live: bool,
) -> Result<Option<Vec<Link>>, AccessError> {
    let seen = chain_with(conn, actor, node, as_if_live)
        .await?
        .ok_or(AccessError::NotFound)?;
    let wanted = segment(&seen, above);
    for (id, _) in &wanted {
        let statement = if *id == node && write {
            "select id from nodes where id = $1 for update"
        } else {
            "select id from nodes where id = $1 for share"
        };
        sqlx::query(statement)
            .bind(id.0)
            .execute(&mut *conn)
            .await?;
    }
    let now = chain_with(conn, actor, node, as_if_live)
        .await?
        .ok_or(AccessError::NotFound)?;
    Ok((segment(&now, above) == wanted).then_some(now))
}

/// The people's assignments on scope `node`, by name.
async fn grants_on(conn: &mut PgConnection, node: NodeId) -> Result<Vec<Grant>, sqlx::Error> {
    let rows = sqlx::query(
        "select u.id, u.email, u.name, u.is_admin, (u.disabled_at is not null) as disabled, \
                r.id as role_id, r.name as role_name, r.perms \
         from assignments a \
         join users u on a.principal_kind = 'user' and u.id = a.principal_id \
         join roles r on r.id = a.role_id \
         where a.node_id = $1 order by u.name, u.id",
    )
    .bind(node.0)
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(Grant {
                user: user_from_row(row)?,
                role: RoleRef {
                    id: row.try_get("role_id")?,
                    name: row.try_get("role_name")?,
                },
                perms: Perms::from_column(row.try_get("perms")?)?,
            })
        })
        .collect()
}
