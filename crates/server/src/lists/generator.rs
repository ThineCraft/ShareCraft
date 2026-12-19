//! Test-only bulk items (D223).
//!
//! Compiled only with the cargo feature `list-generator`, which is off by default and in release
//! builds. It is for the scale tests and the preview server of browser checks: it writes as many
//! items as asked into one list in a single Git commit, and builds the list's rows from Git by
//! the same repair that rebuilds a list. It reads no secret and writes nothing but the list's own
//! ref, its blobs and its rows in the database it is running against.
//!
//! The items are orders, with the values of whichever of these fields the list's type has (found
//! by name): Title, Status, Supplier, Order date and Amount. Their values repeat with different
//! periods, so that every filter and sort key cuts through the whole list, and are the same in
//! every run.

use std::path::Path;

use records::{AccessError, User};
use revisions::{
    Author, CheckpointError, GitError, ItemRecord, ListChange, RevisionStore, Stamp, TypeRef,
};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::{ListError, reconcile, schema};
use crate::AppState;
use crate::lists::ResolvedType;

/// How many items' blobs are written before the next chunk is made.
const CHUNK: usize = 10_000;
/// The value of an amount that is not a number.
pub const NOT_AN_AMOUNT: &str = "n/a";
/// The choices of the Status field.
pub const STATUSES: [&str; 5] = ["Open", "Ordered", "Received", "Paid", "Cancelled"];

/// The `n`th item's status, supplier and order date.
#[must_use]
pub fn order(n: usize) -> (&'static str, String, String) {
    let year = 2025 + (n / STATUSES.len()) % 2;
    let day = (n * 11) % 336;
    (
        STATUSES.get(n % STATUSES.len()).copied().unwrap_or("Open"),
        format!("Supplier {:03}", (n * 7) % 400),
        format!("{year}-{:02}-{:02}", day / 28 + 1, day % 28 + 1),
    )
}

/// The `n`th item's identifier: spread like a random one, but the same in every run.
#[must_use]
pub fn order_id(n: usize) -> Uuid {
    let n = u128::try_from(n).unwrap_or(0) + 1;
    Uuid::from_u128(n.wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835))
}

/// The `n`th item's amount: pounds and pence, or [`NOT_AN_AMOUNT`] for every `bad_every`th item
/// (none when `bad_every` is 0).
#[must_use]
pub fn amount(n: usize, bad_every: usize) -> String {
    if bad_every > 0 && (n + 1).is_multiple_of(bad_every) {
        NOT_AN_AMOUNT.to_owned()
    } else {
        format!("{}.{:02}", n % 5000, n % 100)
    }
}

/// The columns of the list's type that the generator fills.
struct Columns {
    title: Option<Uuid>,
    status: Option<Uuid>,
    supplier: Option<Uuid>,
    order_date: Option<Uuid>,
    amount: Option<Uuid>,
}

impl Columns {
    fn of(resolved: &ResolvedType) -> Columns {
        let named = |name: &str| {
            resolved
                .root
                .fields
                .iter()
                .find(|field| field.column.name == name)
                .map(|field| field.column.id)
        };
        Columns {
            title: named("Title"),
            status: named("Status"),
            supplier: named("Supplier"),
            order_date: named("Order date"),
            amount: named("Amount"),
        }
    }

    fn any(&self) -> bool {
        [
            self.title,
            self.status,
            self.supplier,
            self.order_date,
            self.amount,
        ]
        .iter()
        .any(Option::is_some)
    }
}

/// What every item has in common.
struct Shape {
    list: Uuid,
    content_type: TypeRef,
    columns: Columns,
    by: Author,
    at: String,
    bad_every: usize,
}

impl Shape {
    fn item(&self, n: usize) -> ItemRecord {
        let (status, supplier, date) = order(n);
        let mut values = Map::new();
        let mut put = |column: Option<Uuid>, value: String| {
            if let Some(column) = column {
                values.insert(column.to_string(), Value::String(value));
            }
        };
        put(self.columns.title, format!("Order {n:06}"));
        put(self.columns.status, status.to_owned());
        put(self.columns.supplier, supplier);
        put(self.columns.order_date, date);
        put(self.columns.amount, amount(n, self.bad_every));
        ItemRecord {
            schema: 1,
            id: order_id(n),
            list: self.list,
            content_type: self.content_type.clone(),
            values,
            groups: Map::new(),
            created: Stamp {
                at: self.at.clone(),
                by: self.by.clone(),
            },
            modified: None,
            deleted: None,
            bin_stage: None,
            purged: None,
        }
    }
}

/// Fills `list` with `count` items, in one list-ref commit, and builds their rows. Every
/// `bad_every`th item has an amount that is not a number (none when it is 0). An item written by
/// an earlier call is written again, the same.
///
/// The blobs are written in chunks of 10,000, from several threads, into the library repository
/// before the commit, which then finds them there.
///
/// # Errors
/// `Forbidden` unless `actor` is an administrator; `InvalidRequest` for no items, or a list whose
/// type has none of the fields the generator fills; the list's own errors; or a Git or database
/// failure.
pub async fn fill(
    state: &AppState,
    actor: &User,
    list: Uuid,
    count: u32,
    bad_every: u32,
) -> Result<(), ListError> {
    if !actor.is_admin {
        return Err(AccessError::Forbidden.into());
    }
    if count == 0 {
        return Err(ListError::InvalidRequest);
    }
    let (_, resolved) = schema::guard_list(state, list).await?;
    let columns = Columns::of(&resolved);
    if !columns.any() {
        return Err(ListError::InvalidRequest);
    }
    let shape = Shape {
        list,
        content_type: TypeRef {
            id: resolved.id,
            version: resolved.version,
        },
        columns,
        by: crate::tree::author_of(actor),
        at: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(git_error)?,
        bad_every: usize::try_from(bad_every).unwrap_or(0),
    };
    let total = usize::try_from(count).map_err(|_| ListError::InvalidRequest)?;
    let library = crate::library_path(&state.config().data_dir);
    tokio::task::spawn_blocking(move || commit(&library, &shape, total))
        .await
        .map_err(git_error)??;
    reconcile::repair_list(state, list).await?;
    Ok(())
}

/// Writes the items' blobs a chunk at a time, then the one commit that holds them.
fn commit(library: &Path, shape: &Shape, total: usize) -> Result<(), ListError> {
    let store = RevisionStore::open(library).map_err(git_error)?;
    let tip = store.list_tip(shape.list)?;
    let mut items = Vec::with_capacity(total);
    let mut start = 0;
    while start < total {
        let end = (start + CHUNK).min(total);
        let chunk: Vec<ItemRecord> = (start..end).map(|n| shape.item(n)).collect();
        write_blobs(library, &chunk)?;
        items.extend(chunk);
        start = end;
    }
    store.write_list(&ListChange {
        author: &shape.by,
        message: &format!("Generate {total} items"),
        list: shape.list,
        expected_tip: tip.as_ref(),
        list_record: None,
        items: &items,
        remove: &[],
    })?;
    Ok(())
}

/// Writes each item's file as a blob of the library repository, from several threads, as the
/// store writes it, so that the commit finds the blobs there.
fn write_blobs(library: &Path, items: &[ItemRecord]) -> Result<(), ListError> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
    let part = items.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(part)
            .map(|part| scope.spawn(move || write_part(library, part)))
            .collect();
        for worker in workers {
            worker
                .join()
                .map_err(|_| git_error("a blob writer stopped"))??;
        }
        Ok(())
    })
}

fn write_part(library: &Path, items: &[ItemRecord]) -> Result<(), ListError> {
    let repo = gix::open_opts(library, gix::open::Options::isolated()).map_err(git_error)?;
    for item in items {
        let mut bytes = serde_json::to_vec_pretty(item).map_err(git_error)?;
        bytes.push(b'\n');
        repo.write_blob(&bytes).map_err(git_error)?;
    }
    Ok(())
}

fn git_error(error: impl std::fmt::Display) -> ListError {
    CheckpointError::Git(GitError::new(error)).into()
}
