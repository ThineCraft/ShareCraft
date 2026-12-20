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

use std::io::Write;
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

/// How many items are made before the next chunk is made.
const CHUNK: usize = 10_000;
/// How many items' blobs go into one pack.
const PACK_ITEMS: usize = 250_000;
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
/// The items are made in chunks of 10,000, and their blobs are written, from several threads, as\n/// packs (of at most about 250,000 blobs) in the library repository before the commit, which then\n/// finds them there.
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

/// Makes the items a chunk at a time, writes their blobs into packs, then the one commit that
/// holds them.
fn commit(library: &Path, shape: &Shape, total: usize) -> Result<(), ListError> {
    let store = RevisionStore::open(library).map_err(git_error)?;
    let tip = store.list_tip(shape.list)?;
    let mut items = Vec::with_capacity(total);
    let mut packed = 0;
    while items.len() < total {
        let start = items.len();
        let end = (start + CHUNK).min(total);
        items.extend((start..end).map(|n| shape.item(n)));
        if items.len() - packed >= PACK_ITEMS || items.len() == total {
            write_pack(library, items.get(packed..).unwrap_or_default())?;
            packed = items.len();
        }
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

/// One packed blob: its id, its entry in the pack (header and compressed data) and the CRC-32 of
/// that entry.
struct Packed {
    id: gix::ObjectId,
    entry: Vec<u8>,
    crc: u32,
}

/// Writes each item's file, as the store writes it, as a blob of one new pack (and its index) in
/// the library repository, so that the commit finds the blobs there. A million loose objects
/// would take a file each; a pack is two files however many items it holds. The blobs are
/// compressed from several threads.
fn write_pack(library: &Path, items: &[ItemRecord]) -> Result<(), ListError> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
    let part = items.len().div_ceil(threads).max(1);
    let mut blobs: Vec<Packed> = std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(part)
            .map(|part| scope.spawn(move || pack_part(part)))
            .collect();
        let mut all = Vec::with_capacity(items.len());
        for worker in workers {
            all.extend(
                worker
                    .join()
                    .map_err(|_| git_error("a blob writer stopped"))??,
            );
        }
        Ok::<_, ListError>(all)
    })?;
    // A blob that is in the pack twice would make its index unreadable.
    blobs.sort_by_key(|blob| blob.id);
    blobs.dedup_by(|a, b| a.id == b.id);

    let repo = gix::open_opts(library, gix::open::Options::isolated()).map_err(git_error)?;
    let folder = repo.git_dir().join("objects").join("pack");
    std::fs::create_dir_all(&folder).map_err(git_error)?;

    // The pack: header, the entries, and the hash of all of it. Entries are written in the id
    // order, which is as good as any.
    let mut pack = gix::hash::hasher(gix::hash::Kind::Sha1);
    let mut body = Vec::new();
    let mut put = |bytes: &[u8], body: &mut Vec<u8>| {
        pack.update(bytes);
        body.extend_from_slice(bytes);
    };
    let count = u32::try_from(blobs.len()).map_err(git_error)?;
    let mut header = b"PACK".to_vec();
    header.extend_from_slice(&2_u32.to_be_bytes());
    header.extend_from_slice(&count.to_be_bytes());
    put(&header, &mut body);
    let mut offsets = Vec::with_capacity(blobs.len());
    for blob in &blobs {
        // The index keeps 31-bit offsets: ample for a pack of a few hundred thousand items.
        offsets.push(u32::try_from(body.len()).map_err(git_error)? & 0x7fff_ffff);
        if body.len() > 0x7fff_ffff {
            return Err(git_error("the pack is too big for a 31-bit offset"));
        }
        put(&blob.entry, &mut body);
    }
    let pack_id = pack.try_finalize().map_err(git_error)?;
    body.extend_from_slice(pack_id.as_bytes());

    // The index (version 2): fan-out, ids, CRC-32s, offsets, the pack's hash, its own hash.
    let mut index = vec![0xff, b't', b'O', b'c'];
    index.extend_from_slice(&2_u32.to_be_bytes());
    let mut fanout = [0_u32; 256];
    for blob in &blobs {
        if let Some(slot) = blob
            .id
            .as_bytes()
            .first()
            .and_then(|byte| fanout.get_mut(usize::from(*byte)))
        {
            *slot += 1;
        }
    }
    let mut running = 0_u32;
    for slot in &mut fanout {
        running += *slot;
        index.extend_from_slice(&running.to_be_bytes());
    }
    for blob in &blobs {
        index.extend_from_slice(blob.id.as_bytes());
    }
    for blob in &blobs {
        index.extend_from_slice(&blob.crc.to_be_bytes());
    }
    for offset in &offsets {
        index.extend_from_slice(&offset.to_be_bytes());
    }
    index.extend_from_slice(pack_id.as_bytes());
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(&index);
    index.extend_from_slice(hasher.try_finalize().map_err(git_error)?.as_bytes());

    let name = format!("pack-{}", pack_id.to_hex());
    let (pack_path, index_path) = (
        folder.join(format!("{name}.pack")),
        folder.join(format!("{name}.idx")),
    );
    std::fs::write(&pack_path, &body).map_err(git_error)?;
    // The index goes last: a pack is found by its index.
    std::fs::write(&index_path, &index).map_err(git_error)?;
    Ok(())
}

/// Packs one part of the items: each one's file as a blob, compressed.
fn pack_part(items: &[ItemRecord]) -> Result<Vec<Packed>, ListError> {
    let mut packed = Vec::with_capacity(items.len());
    for item in items {
        let mut bytes = serde_json::to_vec_pretty(item).map_err(git_error)?;
        bytes.push(b'\n');
        let mut id = gix::hash::hasher(gix::hash::Kind::Sha1);
        id.update(format!("blob {}\0", bytes.len()).as_bytes());
        id.update(&bytes);
        let id = id.try_finalize().map_err(git_error)?;

        // The entry's header: the type (3, a blob) and the size, seven bits at a time.
        let mut size = bytes.len();
        let mut first = 0x30 | u8::try_from(size & 0x0f).map_err(git_error)?;
        size >>= 4;
        let mut entry = Vec::with_capacity(bytes.len() / 2 + 16);
        if size > 0 {
            first |= 0x80;
        }
        entry.push(first);
        while size > 0 {
            let mut next = u8::try_from(size & 0x7f).map_err(git_error)?;
            size >>= 7;
            if size > 0 {
                next |= 0x80;
            }
            entry.push(next);
        }
        let mut zlib = flate2::write::ZlibEncoder::new(entry, flate2::Compression::fast());
        zlib.write_all(&bytes).map_err(git_error)?;
        let entry = zlib.finish().map_err(git_error)?;
        let mut crc = flate2::Crc::new();
        crc.update(&entry);
        packed.push(Packed {
            id,
            entry,
            crc: crc.sum(),
        });
    }
    Ok(packed)
}
fn git_error(error: impl std::fmt::Display) -> ListError {
    CheckpointError::Git(GitError::new(error)).into()
}
