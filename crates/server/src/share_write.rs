//! The only module that creates, writes, renames or removes anything on a file share (D153,
//! D156, D157, D162): every write call of the [`ShareFs`](crate::share::ShareFs) seam is made
//! from here, and [`fault_of`] says what each refusal of the share means.

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use collab_core::ids::NodeId;
use sha2::{Digest, Sha256};
use time::Date;
use uuid::Uuid;

use crate::share::{FsBudget, FsKind, Replaced, ShareFs};

/// Files up to this size are read back and their SHA-256 compared after the copy (D156).
pub const READ_BACK_LIMIT: u64 = 256 * 1024 * 1024;

/// The bytes a write check writes and reads back (D155).
const CHECK_BYTES: &[u8; 16] = b"sharecraft-check";

/// One connected folder ShareCraft writes to: its library, the folder, and the seam.
#[derive(Clone)]
pub struct ShareConn {
    pub library: NodeId,
    /// The connected folder; every path is checked inside it.
    pub root: PathBuf,
    pub fs: Arc<dyn ShareFs>,
}

/// What ShareCraft last knew of a file on the share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareBase {
    pub size: u64,
    pub modified_ns: i64,
    pub sha256: Option<String>,
}

/// A file written to the share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    pub size: u64,
    pub modified_ns: i64,
    /// The held path of the share's own version ShareCraft went on top of, kept (D158).
    pub covered: Option<String>,
    /// The file was not on the share any more and was made again.
    pub recreated: bool,
}

/// The sentence of a copy that did not arrive whole.
pub const COPY_SPOILT: &str = "The copy on the file share did not match. It is tried again.";

impl ShareConn {
    /// `relative` (`/` between names) inside the connected folder.
    #[must_use]
    pub fn at(&self, relative: &str) -> PathBuf {
        relative
            .split('/')
            .filter(|name| !name.is_empty())
            .fold(self.root.clone(), |path, name| path.join(name))
    }

    fn fault<T>(&self, result: io::Result<T>) -> Result<T, ShareFault> {
        result.map_err(|e| fault_of(&e))
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ShareFault> + Send + 'static,
) -> Result<T, ShareFault> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|_| Err(ShareFault::Other(FAILED.to_owned())))
}

fn last_name(relative: &str) -> &str {
    relative.rsplit('/').next().unwrap_or(relative)
}

fn parent_of(relative: &str) -> &str {
    relative.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn sha256_of(reader: &mut dyn Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(buffer.get(..read).unwrap_or_default());
    }
    Ok(crate::s3_sign::hex(&hasher.finalize()))
}

/// Makes `relative` and the folders above it inside the connected folder; the holding folder
/// gets the Hidden attribute when it is made.
fn ensure_dirs(c: &ShareConn, relative: &str) -> Result<(), ShareFault> {
    let mut made = String::new();
    for name in relative.split('/').filter(|name| !name.is_empty()) {
        made = join(&made, name);
        match c.fs.create_dir(&c.root, &c.at(&made)) {
            Ok(()) => {
                if made == BIN {
                    // Hidden is a courtesy; a share that refuses it still holds the files.
                    let _ = c.fs.set_hidden(&c.root, &c.at(&made));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(fault_of(&e)),
        }
    }
    Ok(())
}

/// Removes the empty folders from `relative` up to (not including) `stop`; a folder that is not
/// empty ends it.
fn remove_empty_up(c: &ShareConn, relative: &str, stop: &str) {
    let mut current = relative.to_owned();
    while !current.is_empty() && current != stop && current.starts_with(stop) {
        if c.fs.remove_dir(&c.root, &c.at(&current)).is_err() {
            break;
        }
        current = parent_of(&current).to_owned();
    }
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(i64::MAX)
}

/// Writes the stored file `held` (`sha256`, `size` bytes) to `path` on the share (D156): a
/// temporary file in the target's folder, checked, then put in place in one step with the
/// file it replaces kept in the holding folder. `base` is what ShareCraft last knew of the
/// file; `None` makes a new one. When the replaced file differs from `base`, it stays in the
/// holding folder and its held path is answered in `covered` (D158).
///
/// # Errors
/// What the share refused; the temporary file is gone whenever this answers an error.
#[expect(
    clippy::too_many_arguments,
    reason = "the steps of D156 need each of them"
)]
pub async fn write_content(
    c: &ShareConn,
    path: &str,
    held: &Path,
    sha256: &str,
    size: u64,
    base: Option<&ShareBase>,
    entry: Uuid,
    today: Date,
) -> Result<Written, ShareFault> {
    let c = c.clone();
    let path = path.to_owned();
    let held = held.to_path_buf();
    let sha256 = sha256.to_owned();
    let base = base.cloned();
    blocking(move || write_blocking(&c, &path, &held, &sha256, size, base.as_ref(), entry, today))
        .await
}

#[expect(clippy::too_many_arguments, reason = "see write_content")]
fn write_blocking(
    c: &ShareConn,
    path: &str,
    held: &Path,
    sha256: &str,
    size: u64,
    base: Option<&ShareBase>,
    entry: Uuid,
    today: Date,
) -> Result<Written, ShareFault> {
    let folder = parent_of(path);
    let name = last_name(path);
    let temp = join(
        folder,
        &format!(".sharecraft-tmp-{}", Uuid::new_v4().simple()),
    );
    if let Err(fault) = copy_to_temp(c, &temp, held, sha256, size) {
        let _ = c.fs.remove_file(&c.root, &c.at(&temp));
        return Err(fault);
    }
    let answer = put_in_place(c, path, &temp, name, sha256, base, entry, today);
    if answer.is_err() {
        let _ = c.fs.remove_file(&c.root, &c.at(&temp));
    }
    answer
}

/// What ShareCraft writes in a name it reserves for a new file (D156): it tells a reader what
/// the file is, and lets a later try of the same entry know the name as its own (O9).
fn reservation(entry: Uuid) -> Vec<u8> {
    format!(
        "ShareCraft reserved this name for a file it is writing ({}).\n",
        entry.simple()
    )
    .into_bytes()
}

/// Reserves the name `path` for the entry `entry`: `NameTaken` when something has it.
fn reserve_name(c: &ShareConn, path: &str, entry: Uuid) -> Result<(), ShareFault> {
    let mut writer = c.fault(c.fs.create_new(&c.root, &c.at(path)))?;
    let written = writer
        .write_all(&reservation(entry))
        .and_then(|()| writer.flush());
    drop(writer);
    if let Err(e) = written {
        let _ = c.fs.remove_file(&c.root, &c.at(path));
        return Err(fault_of(&e));
    }
    Ok(())
}

/// Whether the file at `path` is the reservation of the entry `entry`.
fn is_reservation(c: &ShareConn, path: &str, entry: Uuid) -> bool {
    let wanted = reservation(entry);
    let Ok(stat) = c.fs.stat_own(&c.root, &c.at(path)) else {
        return false;
    };
    if stat.kind != FsKind::File || stat.size != wanted.len() as u64 {
        return false;
    }
    let mut read = Vec::new();
    c.fs.open_own(&c.root, &c.at(path))
        .and_then(|mut reader| reader.read_to_end(&mut read))
        .is_ok()
        && read == wanted
}

/// Removes the reservation of `entry` at `path`, and nothing else that has the name by then.
fn remove_reservation(c: &ShareConn, path: &str, entry: Uuid) {
    if is_reservation(c, path, entry) {
        let _ = c.fs.remove_file(&c.root, &c.at(path));
    }
}

/// The folders of the holding folder that tries of the entry `entry` kept a covered file in,
/// any day: `covered/<day>/<entry>`, and `<entry>-2` on up when a later try needed its own.
fn entry_dirs(c: &ShareConn, entry: Uuid) -> Vec<String> {
    let id = entry.simple().to_string();
    let covered = format!("{BIN}/covered");
    let mut found = Vec::new();
    for (day, _) in folders(c, &covered) {
        let day_dir = join(&covered, &day);
        for (name, _) in folders(c, &day_dir) {
            let lower = name.to_lowercase();
            let ours = lower == id
                || lower
                    .strip_prefix(&id)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .is_some_and(|n| n.parse::<u32>().is_ok());
            if ours {
                found.push(join(&day_dir, &name));
            }
        }
    }
    found
}

/// The files the tries of the entry `entry` kept in the holding folder (any day).
fn entry_covers(c: &ShareConn, entry: Uuid) -> Vec<String> {
    entry_dirs(c, entry)
        .into_iter()
        .flat_map(|dir| {
            children(c, &dir)
                .into_iter()
                .filter(|(_, kind)| *kind == FsKind::File)
                .map(move |(name, _)| join(&dir, &name))
        })
        .collect()
}

/// The covered files the tries of the entry `entry` left in the holding folder, any day, to be
/// kept: a try that wrote over the share's file and stopped before ShareCraft recorded it leaves
/// one there, for the next try to keep (F4). One that needs no keeping (a reservation, the
/// version ShareCraft knew, `base`) is removed.
pub async fn covers_of(c: &ShareConn, entry: Uuid, base: Option<&ShareBase>) -> Vec<String> {
    let c = c.clone();
    let base = base.cloned();
    blocking(move || {
        let mut keep = Vec::new();
        for held in entry_covers(&c, entry) {
            if nothing_to_keep(&c, &held, base.as_ref(), entry) {
                let _ = c.fs.remove_file(&c.root, &c.at(&held));
                remove_empty_up(&c, parent_of(&held), BIN);
            } else {
                keep.push(held);
            }
        }
        Ok(keep)
    })
    .await
    .unwrap_or_default()
}

/// A free folder in the holding folder for this try's covered file: `<entry>`, or `<entry>-2`
/// on up when an earlier try of the entry kept one there today.
fn free_entry_dir(c: &ShareConn, entry: Uuid, today: Date) -> String {
    let base = format!("{BIN}/covered/{today}/{}", entry.simple());
    let mut candidate = base.clone();
    let mut n = 1;
    while n < 100 && c.fs.stat_own(&c.root, &c.at(&candidate)).is_ok() {
        n += 1;
        candidate = format!("{base}-{n}");
    }
    candidate
}

/// Whether the file at `relative` holds the bytes `sha256` (of `size` bytes).
fn holds(c: &ShareConn, relative: &str, sha256: &str) -> bool {
    let Ok(stat) = c.fs.stat_own(&c.root, &c.at(relative)) else {
        return false;
    };
    stat.kind == FsKind::File
        && stat.size <= READ_BACK_LIMIT
        && c.fs
            .open_own(&c.root, &c.at(relative))
            .and_then(|mut reader| sha256_of(&mut reader))
            .is_ok_and(|sha| sha.eq_ignore_ascii_case(sha256))
}

/// Whether the held file `held` needs no keeping: it is a try's reservation, or the version
/// ShareCraft knew (`base`).
fn nothing_to_keep(c: &ShareConn, held: &str, base: Option<&ShareBase>, entry: Uuid) -> bool {
    is_reservation(c, held, entry) || base.is_some_and(|base| matches_base(c, held, base))
}

fn copy_to_temp(
    c: &ShareConn,
    temp: &str,
    held: &Path,
    sha256: &str,
    size: u64,
) -> Result<(), ShareFault> {
    let mut source = std::fs::File::open(held).map_err(|_| ShareFault::Other(FAILED.to_owned()))?;
    let mut writer = c.fault(c.fs.create_new(&c.root, &c.at(temp)))?;
    c.fault(io::copy(&mut source, &mut writer))?;
    c.fault(writer.flush())?;
    drop(writer);
    let stat = c.fault(c.fs.stat_own(&c.root, &c.at(temp)))?;
    if stat.size != size {
        return Err(ShareFault::Other(COPY_SPOILT.to_owned()));
    }
    if size <= READ_BACK_LIMIT {
        let mut reader = c.fault(c.fs.open_own(&c.root, &c.at(temp)))?;
        let read = c.fault(sha256_of(&mut reader))?;
        if !read.eq_ignore_ascii_case(sha256) {
            return Err(ShareFault::Other(COPY_SPOILT.to_owned()));
        }
    }
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "see write_content")]
fn put_in_place(
    c: &ShareConn,
    path: &str,
    temp: &str,
    name: &str,
    sha256: &str,
    base: Option<&ShareBase>,
    entry: Uuid,
    today: Date,
) -> Result<Written, ShareFault> {
    let mut there = match c.fs.stat_own(&c.root, &c.at(path)) {
        Ok(_) => true,
        Err(e) if fault_of(&e) == ShareFault::Gone => false,
        Err(e) => return Err(fault_of(&e)),
    };
    let earlier = entry_covers(c, entry);
    if !there && let Some(held) = earlier.iter().find(|held| last_name(held) == name) {
        // An earlier try stopped between its two renames (F2): the share's file is in the
        // holding folder and its name is free. It goes back first, and this try is made whole.
        match c.fs.rename(&c.root, &c.at(held), &c.at(path)) {
            Ok(()) => remove_empty_up(c, parent_of(held), BIN),
            Err(e) if fault_of(&e) == ShareFault::NameTaken => {}
            Err(e) => return Err(fault_of(&e)),
        }
        there = c.fs.stat_own(&c.root, &c.at(path)).is_ok();
    } else if there && !earlier.is_empty() && holds(c, path, sha256) {
        // An earlier try put these bytes there and stopped before it was recorded: done. What
        // it covered is answered, unless it needs no keeping.
        let _ = c.fs.remove_file(&c.root, &c.at(temp));
        let covered = earlier
            .into_iter()
            .find(|held| !nothing_to_keep(c, held, base, entry));
        let stat = c.fault(c.fs.stat_own(&c.root, &c.at(path)))?;
        return Ok(Written {
            size: stat.size,
            modified_ns: stat.mtime_ns,
            covered,
            recreated: false,
        });
    }
    let entry_dir = free_entry_dir(c, entry, today);
    let backup = join(&entry_dir, name);
    let mut recreated = false;
    let reserve = match base {
        None => true,
        Some(_) if there => false,
        Some(_) => {
            recreated = true;
            true
        }
    };
    if reserve {
        // The name is taken now, so nobody's file is replaced by a new one. A reservation an
        // earlier try of this entry left is this try's own (O9).
        match reserve_name(c, path, entry) {
            Ok(()) => {}
            Err(ShareFault::NameTaken) if is_reservation(c, path, entry) => {}
            Err(fault) => return Err(fault),
        }
    }
    ensure_dirs(c, &entry_dir).inspect_err(|_| {
        if reserve {
            remove_reservation(c, path, entry);
        }
    })?;
    let replaced =
        c.fs.replace(&c.root, &c.at(path), &c.at(temp), &c.at(&backup));
    let failed = match replaced {
        Ok(Replaced::WithBackup | Replaced::TwoRenames) => None,
        Err(e) if fault_of(&e) == ShareFault::Unsupported => {
            two_renames(c, path, temp, &backup).err()
        }
        Err(e) => Some(fault_of(&e)),
    };
    if let Some(fault) = failed {
        if reserve {
            remove_reservation(c, path, entry);
        }
        remove_empty_up(c, &entry_dir, BIN);
        return Err(fault);
    }
    // Judged after the replace, so a change made meanwhile is never lost (D158).
    let unchanged = nothing_to_keep(c, &backup, base, entry);
    let covered = if unchanged {
        let _ = c.fs.remove_file(&c.root, &c.at(&backup));
        remove_empty_up(c, &entry_dir, BIN);
        None
    } else {
        Some(backup)
    };
    let stat = c.fault(c.fs.stat_own(&c.root, &c.at(path)))?;
    Ok(Written {
        size: stat.size,
        modified_ns: stat.mtime_ns,
        covered,
        recreated,
    })
}

fn two_renames(c: &ShareConn, path: &str, temp: &str, backup: &str) -> Result<(), ShareFault> {
    c.fault(c.fs.rename(&c.root, &c.at(path), &c.at(backup)))?;
    if let Err(e) = c.fs.rename(&c.root, &c.at(temp), &c.at(path)) {
        // Put the share's file back where it was.
        let _ = c.fs.rename(&c.root, &c.at(backup), &c.at(path));
        return Err(fault_of(&e));
    }
    Ok(())
}

/// Whether the file at `relative` is the version `base` describes: the same size and time, or
/// the same SHA-256.
fn matches_base(c: &ShareConn, relative: &str, base: &ShareBase) -> bool {
    let Ok(stat) = c.fs.stat_own(&c.root, &c.at(relative)) else {
        return false;
    };
    if stat.size == base.size && stat.mtime_ns == base.modified_ns {
        return true;
    }
    let Some(expected) = &base.sha256 else {
        return false;
    };
    if stat.size != base.size || stat.size > READ_BACK_LIMIT {
        return false;
    }
    c.fs.open_own(&c.root, &c.at(relative))
        .and_then(|mut reader| sha256_of(&mut reader))
        .is_ok_and(|sha| sha.eq_ignore_ascii_case(expected))
}

/// Makes the folder `path` and any above it; one that is there already is fine.
///
/// # Errors
/// What the share refused.
pub async fn make_dir(c: &ShareConn, path: &str) -> Result<(), ShareFault> {
    let c = c.clone();
    let path = path.to_owned();
    blocking(move || match c.fs.create_dir(&c.root, &c.at(&path)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            match c.fs.stat_own(&c.root, &c.at(&path)) {
                Ok(stat) if stat.kind == FsKind::Dir => Ok(()),
                _ => Err(ShareFault::NameTaken),
            }
        }
        Err(e) if fault_of(&e) == ShareFault::Gone => ensure_dirs(&c, &path),
        Err(e) => Err(fault_of(&e)),
    })
    .await
}

/// Renames or moves `from` to `to`; never replaces what is at `to`. A move into a folder that
/// is not there yet makes the folder.
///
/// # Errors
/// What the share refused; `NameTaken` when `to` is taken.
pub async fn rename(c: &ShareConn, from: &str, to: &str) -> Result<(), ShareFault> {
    let c = c.clone();
    let from = from.to_owned();
    let to = to.to_owned();
    blocking(move || {
        let parent = parent_of(&to);
        if !parent.is_empty() && c.fs.stat_own(&c.root, &c.at(parent)).is_err() {
            ensure_dirs(&c, parent)?;
        }
        c.fault(c.fs.rename(&c.root, &c.at(&from), &c.at(&to)))
    })
    .await
}

/// Moves `path` into the holding folder at `deleted/<today>/<entry>/<name>` (D162) and answers
/// that held path.
///
/// # Errors
/// What the share refused.
pub async fn to_bin(
    c: &ShareConn,
    path: &str,
    entry: Uuid,
    today: Date,
) -> Result<String, ShareFault> {
    let c = c.clone();
    let path = path.to_owned();
    blocking(move || {
        let entry_dir = format!("{BIN}/deleted/{today}/{}", entry.simple());
        let held = join(&entry_dir, last_name(&path));
        ensure_dirs(&c, &entry_dir)?;
        if let Err(e) = c.fs.rename(&c.root, &c.at(&path), &c.at(&held)) {
            remove_empty_up(&c, &entry_dir, BIN);
            return Err(fault_of(&e));
        }
        Ok(held)
    })
    .await
}

/// Puts the held item `held` back at `to` (a restore), making the folders above it.
///
/// # Errors
/// What the share refused; `NameTaken` when `to` is taken.
pub async fn from_bin(c: &ShareConn, held: &str, to: &str) -> Result<(), ShareFault> {
    let c = c.clone();
    let held = held.to_owned();
    let to = to.to_owned();
    blocking(move || {
        let parent = parent_of(&to);
        if !parent.is_empty() {
            ensure_dirs(&c, parent)?;
        }
        c.fault(c.fs.rename(&c.root, &c.at(&held), &c.at(&to)))?;
        remove_empty_up(&c, parent_of(&held), BIN);
        Ok(())
    })
    .await
}

/// Removes the held item `held` for good, with what is inside it, then its empty folders.
///
/// # Errors
/// What the share refused; an item that is gone already is fine.
pub async fn purge_held(c: &ShareConn, held: &str) -> Result<(), ShareFault> {
    let c = c.clone();
    let held = held.to_owned();
    blocking(move || {
        if !held.starts_with(&format!("{BIN}/")) {
            return Err(ShareFault::Escape);
        }
        match remove_tree(&c, &held) {
            Ok(()) | Err(ShareFault::Gone) => {}
            Err(fault) => return Err(fault),
        }
        remove_empty_up(&c, parent_of(&held), BIN);
        Ok(())
    })
    .await
}

fn listing_budget() -> FsBudget {
    FsBudget::new(1_000_000, Instant::now() + Duration::from_secs(300))
}

fn remove_tree(c: &ShareConn, relative: &str) -> Result<(), ShareFault> {
    let stat = c.fault(c.fs.stat_own(&c.root, &c.at(relative)))?;
    if stat.kind != FsKind::Dir {
        return c.fault(c.fs.remove_file(&c.root, &c.at(relative)));
    }
    let children = c.fault(c.fs.list_own(&c.root, &c.at(relative), &listing_budget()))?;
    for child in children {
        let Some(name) = child.name else {
            return Err(ShareFault::BadName);
        };
        let path = join(relative, &name);
        match child.kind {
            FsKind::Dir => remove_tree(c, &path)?,
            _ => c.fault(c.fs.remove_file(&c.root, &c.at(&path)))?,
        }
    }
    c.fault(c.fs.remove_dir(&c.root, &c.at(relative)))
}

/// Whether ShareCraft can write in the connected folder (D155): makes the holding folder,
/// writes 16 bytes under one check name, reads them back, renames the file to a second check
/// name and removes it.
///
/// # Errors
/// The first step the share refused.
pub async fn write_check(c: &ShareConn) -> Result<(), ShareFault> {
    let c = c.clone();
    blocking(move || {
        ensure_dirs(&c, BIN)?;
        let first = format!(".sharecraft-write-check-{}.tmp", Uuid::new_v4().simple());
        let second = format!(".sharecraft-write-check-{}.tmp", Uuid::new_v4().simple());
        let answer = check_steps(&c, &first, &second);
        let _ = c.fs.remove_file(&c.root, &c.at(&first));
        let _ = c.fs.remove_file(&c.root, &c.at(&second));
        answer
    })
    .await
}

fn check_steps(c: &ShareConn, first: &str, second: &str) -> Result<(), ShareFault> {
    let mut writer = c.fault(c.fs.create_new(&c.root, &c.at(first)))?;
    c.fault(writer.write_all(CHECK_BYTES))?;
    c.fault(writer.flush())?;
    drop(writer);
    let mut read = Vec::new();
    let mut reader = c.fault(c.fs.open_own(&c.root, &c.at(first)))?;
    c.fault(reader.read_to_end(&mut read))?;
    if read != CHECK_BYTES {
        return Err(ShareFault::Other(COPY_SPOILT.to_owned()));
    }
    c.fault(c.fs.rename(&c.root, &c.at(first), &c.at(second)))?;
    c.fault(c.fs.remove_file(&c.root, &c.at(second)))
}

/// Removes ShareCraft's temporary and write-check files older than `older_than` anywhere in the
/// connected folder (outside the holding folder); answers how many went.
pub async fn sweep_temps(c: &ShareConn, older_than: Duration) -> usize {
    let c = c.clone();
    blocking(move || {
        let mut found = Vec::new();
        collect_temps(&c, "", &mut found);
        Ok(remove_stale(&c, &found, older_than))
    })
    .await
    .unwrap_or(0)
}

/// Removes those of `temps` (path, modified time) older than `older_than`; answers how many
/// went. The listing finds them; this keeps a sweep from walking the share twice.
pub async fn sweep_these(c: &ShareConn, temps: Vec<(String, i64)>, older_than: Duration) -> usize {
    let c = c.clone();
    blocking(move || Ok(remove_stale(&c, &temps, older_than)))
        .await
        .unwrap_or(0)
}

fn remove_stale(c: &ShareConn, temps: &[(String, i64)], older_than: Duration) -> usize {
    let limit = i64::try_from(older_than.as_nanos()).unwrap_or(i64::MAX);
    let cutoff = now_ns().saturating_sub(limit);
    temps
        .iter()
        .filter(|(path, modified)| {
            *modified < cutoff
                && is_temp(last_name(path))
                && c.fs.remove_file(&c.root, &c.at(path)).is_ok()
        })
        .count()
}

fn is_temp(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with(".sharecraft-tmp-") || lower.starts_with(".sharecraft-write-check-")
}

fn collect_temps(c: &ShareConn, relative: &str, found: &mut Vec<(String, i64)>) {
    let Ok(children) = c.fs.list_own(&c.root, &c.at(relative), &listing_budget()) else {
        return;
    };
    for child in children {
        let Some(name) = child.name else { continue };
        let path = join(relative, &name);
        match child.kind {
            FsKind::Dir if !name.eq_ignore_ascii_case(BIN) => collect_temps(c, &path, found),
            FsKind::File if is_temp(&name) => found.push((path, child.mtime_ns)),
            _ => {}
        }
    }
}

/// Removes the held items in the holding folder whose date folder is before `cutoff`, except
/// those named in `keep` (D162); answers how many went. Nothing outside the holding folder is
/// touched.
pub async fn sweep_holding(c: &ShareConn, cutoff: Date, keep: &HashSet<String>) -> usize {
    let c = c.clone();
    let keep = keep.clone();
    blocking(move || {
        let mut removed = 0;
        for kind in ["deleted", "covered"] {
            let kind_dir = format!("{BIN}/{kind}");
            for (date_name, _) in folders(&c, &kind_dir) {
                let date_dir = join(&kind_dir, &date_name);
                let Some(date) = date_named(&date_name) else {
                    continue;
                };
                if date >= cutoff {
                    continue;
                }
                for (entry_name, _) in folders(&c, &date_dir) {
                    let entry_dir = join(&date_dir, &entry_name);
                    for (item, _) in children(&c, &entry_dir) {
                        let held = join(&entry_dir, &item);
                        if keep.contains(&held) {
                            continue;
                        }
                        if remove_tree(&c, &held).is_ok() {
                            removed += 1;
                        }
                    }
                    let _ = c.fs.remove_dir(&c.root, &c.at(&entry_dir));
                }
                let _ = c.fs.remove_dir(&c.root, &c.at(&date_dir));
            }
        }
        Ok(removed)
    })
    .await
    .unwrap_or(0)
}

/// The date a holding folder's date folder (`2026-12-02`) names.
fn date_named(name: &str) -> Option<Date> {
    let mut parts = name.split('-');
    let year = parts.next()?.parse().ok()?;
    let month: u8 = parts.next()?.parse().ok()?;
    let day = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Date::from_calendar_date(year, time::Month::try_from(month).ok()?, day).ok()
}

fn children(c: &ShareConn, relative: &str) -> Vec<(String, FsKind)> {
    c.fs.list_own(&c.root, &c.at(relative), &listing_budget())
        .map(|entries| {
            entries
                .into_iter()
                .filter_map(|entry| entry.name.map(|name| (name, entry.kind)))
                .collect()
        })
        .unwrap_or_default()
}

fn folders(c: &ShareConn, relative: &str) -> Vec<(String, FsKind)> {
    children(c, relative)
        .into_iter()
        .filter(|(_, kind)| *kind == FsKind::Dir)
        .collect()
}

/// What a refused or failed step on a share comes to, whatever the platform said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareFault {
    /// The file is open in another program that does not share it (Word, Excel).
    Locked,
    /// The server's account (or stored login) may not change it.
    Denied,
    /// The share or the account's quota is full.
    Full,
    /// The share cannot be reached.
    Offline,
    /// It is not there.
    Gone,
    /// The name is taken.
    NameTaken,
    /// The file server refuses the name.
    BadName,
    /// The file server cannot do this.
    Unsupported,
    /// The path leaves the connected folder (a link, a junction, `..`).
    Escape,
    /// Anything else, with ShareCraft's own words for it (never the platform's text).
    Other(String),
}

/// Windows codes (`GetLastError`) and what they mean.
const WINDOWS_CODES: &[(i32, ShareFault)] = &[
    // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    (32, ShareFault::Locked),
    (33, ShareFault::Locked),
    // ERROR_UNABLE_TO_REMOVE_REPLACED: ReplaceFileW could not take the old file away, which
    // on a share is another program holding it; both files keep their names.
    (1175, ShareFault::Locked),
    // ERROR_ACCESS_DENIED, ERROR_WRITE_PROTECT
    (5, ShareFault::Denied),
    (19, ShareFault::Denied),
    // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL, ERROR_DISK_QUOTA_EXCEEDED
    (39, ShareFault::Full),
    (112, ShareFault::Full),
    (1295, ShareFault::Full),
    // ERROR_BAD_NETPATH, ERROR_NETNAME_DELETED, ERROR_BAD_NET_NAME, ERROR_SEM_TIMEOUT,
    // ERROR_NETWORK_UNREACHABLE
    (53, ShareFault::Offline),
    (64, ShareFault::Offline),
    (67, ShareFault::Offline),
    (121, ShareFault::Offline),
    (1231, ShareFault::Offline),
    // ERROR_FILE_EXISTS, ERROR_ALREADY_EXISTS
    (80, ShareFault::NameTaken),
    (183, ShareFault::NameTaken),
    // ERROR_INVALID_NAME
    (123, ShareFault::BadName),
    // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND
    (2, ShareFault::Gone),
    (3, ShareFault::Gone),
    // ERROR_NOT_SUPPORTED
    (50, ShareFault::Unsupported),
];

/// Linux codes (`errno`) and what they mean; a CIFS mount answers a sharing violation with
/// `EBUSY` or `ETXTBSY`.
const UNIX_CODES: &[(i32, ShareFault)] = &[
    (13, ShareFault::Denied),      // EACCES
    (1, ShareFault::Denied),       // EPERM
    (30, ShareFault::Denied),      // EROFS
    (28, ShareFault::Full),        // ENOSPC
    (122, ShareFault::Full),       // EDQUOT
    (17, ShareFault::NameTaken),   // EEXIST
    (2, ShareFault::Gone),         // ENOENT
    (5, ShareFault::Offline),      // EIO
    (110, ShareFault::Offline),    // ETIMEDOUT
    (112, ShareFault::Offline),    // EHOSTDOWN
    (107, ShareFault::Offline),    // ENOTCONN
    (16, ShareFault::Locked),      // EBUSY
    (26, ShareFault::Locked),      // ETXTBSY
    (36, ShareFault::BadName),     // ENAMETOOLONG
    (95, ShareFault::Unsupported), // EOPNOTSUPP
];

/// What the refusal `e` of a step on a share means (D159, D161). The platform's code decides
/// when there is one; otherwise its kind does (the seam's own refusals, and the test share).
#[must_use]
pub fn fault_of(e: &io::Error) -> ShareFault {
    if e.kind() == io::ErrorKind::PermissionDenied && e.to_string() == "path refused" {
        return ShareFault::Escape;
    }
    if let Some(code) = e.raw_os_error() {
        let table = if cfg!(windows) {
            WINDOWS_CODES
        } else {
            UNIX_CODES
        };
        if let Some((_, fault)) = table.iter().find(|(c, _)| *c == code) {
            return fault.clone();
        }
    }
    match e.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => ShareFault::Denied,
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => ShareFault::Full,
        io::ErrorKind::ResourceBusy | io::ErrorKind::ExecutableFileBusy => ShareFault::Locked,
        io::ErrorKind::AlreadyExists => ShareFault::NameTaken,
        io::ErrorKind::NotFound => ShareFault::Gone,
        io::ErrorKind::InvalidFilename => ShareFault::BadName,
        io::ErrorKind::Unsupported => ShareFault::Unsupported,
        io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::NotConnected
        | io::ErrorKind::TimedOut
        | io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::NetworkDown
        | io::ErrorKind::BrokenPipe => ShareFault::Offline,
        _ => ShareFault::Other(FAILED.to_owned()),
    }
}

/// The sentence of a step that failed for a reason ShareCraft does not name.
pub const FAILED: &str = "The file share refused the change.";

/// The name of ShareCraft's own holding folder in a connected folder.
pub const BIN: &str = ".sharecraft-bin";

/// Whether `name` is one of ShareCraft's own on a share: a temporary file, a write check's file
/// or the holding folder. The listing never shows them.
#[must_use]
pub fn is_ours(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower == BIN
        || lower.starts_with(".sharecraft-tmp-")
        || lower.starts_with(".sharecraft-write-check-")
}
