//! Read-only access to file shares and bounded directory listings.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use collab_core::ids::NodeId;
use records::{
    SharePath, SourceConfig, SourceStatus, approved_root, external_tag, hidden_by_default,
    reserved_name, windows_safe_name,
};
use tokio::task::JoinSet;

use crate::AppState;
use crate::blobs::Held;
use crate::source::{ContentMode, EntryKind, Listing, Look, SourceCaps, StorageSource, TreeEntry};
use crate::source_sync::{Hidden, SyncError};

/// What `share_write` offers the integration tests (its module is the crate's own).
pub mod write {
    pub use crate::share_write::*;
}

pub use crate::share_queue::sweep_share_holding;

const HIDDEN_ATTRIBUTE: u32 = 0x2;
const SYSTEM_ATTRIBUTE: u32 = 0x4;
const OFFLINE_ATTRIBUTES: u32 = 0x1000 | 0x40000 | 0x400000;
const MAX_RELATIVE_CHARS: usize = 400;

/// What an entry in a share is without following it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    File,
    Dir,
    /// A symbolic link, junction or other name-surrogate reparse point.
    Link,
    Other,
}

/// One child returned by a single-folder listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsEntry {
    /// `None` when the operating-system name is not Unicode.
    pub name: Option<String>,
    pub kind: FsKind,
    pub size: u64,
    pub mtime_ns: i64,
    pub attributes: u32,
}

/// Metadata read without following a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsStat {
    pub kind: FsKind,
    pub size: u64,
    pub mtime_ns: i64,
    pub attributes: u32,
}

/// The file-system seam. Its write calls are used by `share_write` alone (D153).
///
/// Every operation receives the approved root and performs its own canonical containment check,
/// so a caller cannot accidentally list or open through an unchecked ancestor link. There remains
/// a small accepted check-then-use window if an ancestor is replaced after canonicalization and
/// before the operating-system operation; closing it needs handle-relative APIs that require
/// unsafe code or another crate. Canonicalization is therefore done immediately before use.
///
/// Hard-linked files are a known residual risk: stable Rust exposes no Windows link-count API, so
/// this seam cannot identify two names for the same file object without unsafe code or a new crate.
pub trait ShareFs: Send + Sync + 'static {
    /// Lists one folder within `approved_root`, never follows its final link, and stops at `budget`.
    fn list(&self, approved_root: &Path, dir: &Path, budget: &FsBudget)
    -> io::Result<Vec<FsEntry>>;
    /// Reads metadata and never follows a link.
    fn stat(&self, approved_root: &Path, path: &Path) -> io::Result<FsStat>;
    /// Opens one contained file read-only.
    fn open(&self, approved_root: &Path, path: &Path) -> io::Result<Box<dyn Read + Send>>;
    /// Resolves links and refuses a result outside `approved_root`.
    fn canonical(&self, approved_root: &Path, path: &Path) -> io::Result<PathBuf>;
    /// The file-system identity of a contained `path` (read only), so two names for one folder
    /// can be told apart from two folders: a case-insensitive CIFS mount on Linux gives
    /// `/mnt/s/Projects` and `/mnt/s/projects` different canonical paths. `None` where the
    /// platform offers no stable identity; callers then rely on path comparisons alone.
    fn identity(&self, _approved_root: &Path, _path: &Path) -> io::Result<Option<FileIdentity>> {
        Ok(None)
    }

    // The write calls (D153). Only `share_write` calls them. Each checks containment first: the
    // canonical folder the path is in must be inside `approved_root` after links are resolved,
    // and the last name must be a plain name. A seam that does not write answers `Unsupported`.

    /// Creates the new file `path` and opens it for writing; `AlreadyExists` if the name is
    /// taken. The file is flushed to disk when the writer is flushed.
    fn create_new(&self, _approved_root: &Path, _path: &Path) -> io::Result<Box<dyn Write + Send>> {
        Err(unsupported())
    }

    /// Replaces `target` with `with` in one step, the replaced file moved to `backup` (D156).
    fn replace(
        &self,
        _approved_root: &Path,
        _target: &Path,
        _with: &Path,
        _backup: &Path,
    ) -> io::Result<Replaced> {
        Err(unsupported())
    }

    /// Renames `from` to `to`; never replaces anything: `AlreadyExists` when `to` is taken.
    fn rename(&self, _approved_root: &Path, _from: &Path, _to: &Path) -> io::Result<()> {
        Err(unsupported())
    }

    /// Makes the folder `path`; `AlreadyExists` when something has that name.
    fn create_dir(&self, _approved_root: &Path, _path: &Path) -> io::Result<()> {
        Err(unsupported())
    }

    /// Removes the file `path`.
    fn remove_file(&self, _approved_root: &Path, _path: &Path) -> io::Result<()> {
        Err(unsupported())
    }

    /// Removes the empty folder `path`.
    fn remove_dir(&self, _approved_root: &Path, _path: &Path) -> io::Result<()> {
        Err(unsupported())
    }

    /// Gives `path` the Hidden attribute (Windows); nothing elsewhere.
    fn set_hidden(&self, _approved_root: &Path, _path: &Path) -> io::Result<()> {
        Err(unsupported())
    }

    /// [`ShareFs::stat`] for what ShareCraft writes: its temporary files and what is in its
    /// holding folder, which the read calls refuse to name. The last name is not followed.
    fn stat_own(&self, approved_root: &Path, path: &Path) -> io::Result<FsStat> {
        self.stat(approved_root, path)
    }

    /// [`ShareFs::open`] for what ShareCraft writes (see [`ShareFs::stat_own`]).
    fn open_own(&self, approved_root: &Path, path: &Path) -> io::Result<Box<dyn Read + Send>> {
        self.open(approved_root, path)
    }

    /// [`ShareFs::list`] for ShareCraft's holding folder (see [`ShareFs::stat_own`]).
    fn list_own(
        &self,
        approved_root: &Path,
        dir: &Path,
        budget: &FsBudget,
    ) -> io::Result<Vec<FsEntry>> {
        self.list(approved_root, dir, budget)
    }
}

/// How a replace was made (D156, D157).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replaced {
    /// One call (`ReplaceFileW`) moved the replaced file to the backup name.
    WithBackup,
    /// The target was renamed to the backup name, then the new file onto its name: the name is
    /// missing for an instant (Linux, or a server without `ReplaceFileW`).
    TwoRenames,
}

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "not supported")
}

/// What identifies a file or folder on its file system, whatever name reaches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}

/// A deadline and shared entry allowance used by all folder reads in one listing.
#[derive(Clone)]
pub struct FsBudget {
    remaining: Arc<AtomicUsize>,
    deadline: Instant,
}

impl FsBudget {
    #[must_use]
    pub fn new(max_entries: usize, deadline: Instant) -> Self {
        Self {
            remaining: Arc::new(AtomicUsize::new(max_entries)),
            deadline,
        }
    }

    /// Claims room for one enumerated entry.
    pub fn claim(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "listing timed out"));
        }
        self.remaining
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .map(|_| ())
            .map_err(|_| io::Error::new(io::ErrorKind::FileTooLarge, "entry limit exceeded"))
    }
}

/// The operating-system implementation of [`ShareFs`].
pub struct OsFs;

impl ShareFs for OsFs {
    fn list(
        &self,
        approved_root: &Path,
        dir: &Path,
        budget: &FsBudget,
    ) -> io::Result<Vec<FsEntry>> {
        canonical_within(approved_root, dir)?;
        let dir_meta = fs::symlink_metadata(dir)?;
        if kind(&dir_meta) != FsKind::Dir {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a folder"));
        }
        let canonical = canonical_within(approved_root, dir)?;
        let mut entries = Vec::new();
        for answer in fs::read_dir(canonical)? {
            let entry = answer?;
            budget.claim()?;
            let meta = fs::symlink_metadata(entry.path())?;
            entries.push(FsEntry {
                name: entry.file_name().into_string().ok(),
                kind: kind(&meta),
                size: meta.len(),
                mtime_ns: modified_ns(&meta),
                attributes: attributes(&meta),
            });
        }
        Ok(entries)
    }

    fn stat(&self, approved_root: &Path, path: &Path) -> io::Result<FsStat> {
        canonical_within(approved_root, path)?;
        let meta = fs::symlink_metadata(path)?;
        Ok(FsStat {
            kind: kind(&meta),
            size: meta.len(),
            mtime_ns: modified_ns(&meta),
            attributes: attributes(&meta),
        })
    }

    fn open(&self, approved_root: &Path, path: &Path) -> io::Result<Box<dyn Read + Send>> {
        canonical_within(approved_root, path)?;
        let meta = fs::symlink_metadata(path)?;
        if kind(&meta) != FsKind::File {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
        }
        let canonical = canonical_within(approved_root, path)?;
        fs::File::open(canonical).map(|file| Box::new(file) as Box<dyn Read + Send>)
    }

    fn canonical(&self, approved_root: &Path, path: &Path) -> io::Result<PathBuf> {
        canonical_within(approved_root, path)
    }

    fn identity(&self, approved_root: &Path, path: &Path) -> io::Result<Option<FileIdentity>> {
        // Where there is no identity to read, nothing touches the share: each lookup here runs
        // inside a connect's timed canonical lookup.
        if cfg!(not(unix)) {
            return Ok(None);
        }
        let canonical = canonical_within(approved_root, path)?;
        os_identity(&canonical)
    }

    fn create_new(&self, approved_root: &Path, path: &Path) -> io::Result<Box<dyn Write + Send>> {
        let path = contained_new(approved_root, path)?;
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(Box::new(SyncedFile(file)))
    }

    fn replace(
        &self,
        approved_root: &Path,
        target: &Path,
        with: &Path,
        backup: &Path,
    ) -> io::Result<Replaced> {
        let target = contained_new(approved_root, target)?;
        let with = contained_new(approved_root, with)?;
        let backup = contained_new(approved_root, backup)?;
        os_replace(&target, &with, &backup)
    }

    fn rename(&self, approved_root: &Path, from: &Path, to: &Path) -> io::Result<()> {
        let from = contained_new(approved_root, from)?;
        let to = contained_new(approved_root, to)?;
        os_rename_no_replace(&from, &to)
    }

    fn create_dir(&self, approved_root: &Path, path: &Path) -> io::Result<()> {
        fs::create_dir(contained_new(approved_root, path)?)
    }

    fn remove_file(&self, approved_root: &Path, path: &Path) -> io::Result<()> {
        fs::remove_file(contained_new(approved_root, path)?)
    }

    fn remove_dir(&self, approved_root: &Path, path: &Path) -> io::Result<()> {
        fs::remove_dir(contained_new(approved_root, path)?)
    }

    fn set_hidden(&self, approved_root: &Path, path: &Path) -> io::Result<()> {
        os_set_hidden(&contained_new(approved_root, path)?)
    }

    fn stat_own(&self, approved_root: &Path, path: &Path) -> io::Result<FsStat> {
        let meta = fs::symlink_metadata(contained_new(approved_root, path)?)?;
        Ok(FsStat {
            kind: kind(&meta),
            size: meta.len(),
            mtime_ns: modified_ns(&meta),
            attributes: attributes(&meta),
        })
    }

    fn open_own(&self, approved_root: &Path, path: &Path) -> io::Result<Box<dyn Read + Send>> {
        let path = contained_new(approved_root, path)?;
        if kind(&fs::symlink_metadata(&path)?) != FsKind::File {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
        }
        fs::File::open(path).map(|file| Box::new(file) as Box<dyn Read + Send>)
    }

    fn list_own(
        &self,
        approved_root: &Path,
        dir: &Path,
        budget: &FsBudget,
    ) -> io::Result<Vec<FsEntry>> {
        let dir = canonical_folder_within(approved_root, dir)?;
        if kind(&fs::metadata(&dir)?) != FsKind::Dir {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a folder"));
        }
        let mut entries = Vec::new();
        for answer in fs::read_dir(dir)? {
            let entry = answer?;
            budget.claim()?;
            let meta = fs::symlink_metadata(entry.path())?;
            entries.push(FsEntry {
                name: entry.file_name().into_string().ok(),
                kind: kind(&meta),
                size: meta.len(),
                mtime_ns: modified_ns(&meta),
                attributes: attributes(&meta),
            });
        }
        Ok(entries)
    }
}

/// A file being written to a share: flushing it also flushes it to disk.
struct SyncedFile(fs::File);

impl Write for SyncedFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()?;
        self.0.sync_all()
    }
}

/// `path` for a write call: its folder resolved (links followed) and inside `approved_root`,
/// and its last name a plain name, never `.`, `..` or a root. Answers the folder's canonical
/// path joined with that name; the name itself is not followed, so a link there is renamed or
/// removed as itself, never what it points at.
fn contained_new(approved_root: &Path, path: &Path) -> io::Result<PathBuf> {
    let name = match path.components().next_back() {
        Some(std::path::Component::Normal(name)) => name.to_owned(),
        _ => return Err(path_refused()),
    };
    let parent = path.parent().ok_or_else(path_refused)?;
    let parent = canonical_folder_within(approved_root, parent)?;
    Ok(parent.join(name))
}

/// [`canonical_within`] for the folder of a write: the same resolution and the same test that
/// it stays inside `approved_root`, by whole names (case aside on Windows), but a folder of
/// ShareCraft's own (the holding folder), which the typed share path refuses to name, may be
/// written in.
fn canonical_folder_within(approved_root: &Path, path: &Path) -> io::Result<PathBuf> {
    let canonical_root = fs::canonicalize(approved_root)?;
    let canonical_path = fs::canonicalize(path)?;
    let names = |path: &Path| -> Vec<String> {
        path.components()
            .map(|c| {
                let text = c.as_os_str().to_string_lossy();
                if cfg!(windows) {
                    text.to_lowercase()
                } else {
                    text.into_owned()
                }
            })
            .collect()
    };
    let root = names(&canonical_root);
    let candidate = names(&canonical_path);
    if candidate.len() >= root.len() && candidate.get(..root.len()) == Some(root.as_slice()) {
        Ok(canonical_path)
    } else {
        Err(path_refused())
    }
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Codes `ReplaceFileW` answers when the file server cannot do it: the two renames are used.
#[cfg(windows)]
const REPLACE_UNSUPPORTED: [i32; 2] = [1, 50];
/// `ERROR_UNABLE_TO_MOVE_REPLACEMENT_2`: the replaced file is at the backup name already and the
/// replacement still under its own; renaming it onto the target finishes the replace.
#[cfg(windows)]
const MOVE_REPLACEMENT_2: i32 = 1177;

#[cfg(windows)]
fn os_replace(target: &Path, with: &Path, backup: &Path) -> io::Result<Replaced> {
    match windows_replace(&wide(target), &wide(with), &wide(backup)) {
        Ok(()) => Ok(Replaced::WithBackup),
        Err(e) if e.raw_os_error() == Some(MOVE_REPLACEMENT_2) => {
            os_rename_no_replace(with, target)?;
            Ok(Replaced::WithBackup)
        }
        Err(e)
            if e.raw_os_error()
                .is_some_and(|c| REPLACE_UNSUPPORTED.contains(&c)) =>
        {
            two_renames(target, with, backup)
        }
        Err(e) => Err(e),
    }
}

#[cfg(not(windows))]
fn os_replace(target: &Path, with: &Path, backup: &Path) -> io::Result<Replaced> {
    two_renames(target, with, backup)
}

/// The replace where one call cannot make it: the target to the backup name, then the new file
/// onto its name; if the second fails, the target is put back.
fn two_renames(target: &Path, with: &Path, backup: &Path) -> io::Result<Replaced> {
    os_rename_no_replace(target, backup)?;
    if let Err(e) = os_rename_no_replace(with, target) {
        if let Err(back) = os_rename_no_replace(backup, target) {
            eprintln!("sharecraft-server: a replaced file could not be put back: {back}");
        }
        return Err(e);
    }
    Ok(Replaced::TwoRenames)
}

/// The one unsafe call of a replace: `ReplaceFileW` on NUL-ended wide paths.
#[cfg(windows)]
#[allow(unsafe_code)]
fn windows_replace(target: &[u16], with: &[u16], backup: &[u16]) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW};
    // SAFETY: the three paths are NUL-ended and outlive the call; the two reserved pointers are
    // null, as the function asks.
    let done = unsafe {
        ReplaceFileW(
            target.as_ptr(),
            with.as_ptr(),
            backup.as_ptr(),
            REPLACEFILE_IGNORE_MERGE_ERRORS,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if done == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// A rename that never replaces: `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` answers
/// `ERROR_ALREADY_EXISTS` for a taken name (a change of case only is a rename of the same file).
#[cfg(windows)]
#[allow(unsafe_code)]
fn os_rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both paths are NUL-ended and outlive the call; no flag asks for a replace.
    let done = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
    if done == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Elsewhere the steps of [`no_replace::rename`] on the operating system: one call that refuses
/// a taken name (`renameat2` with `RENAME_NOREPLACE` on Linux), else a hard link or a claimed
/// folder; never a look followed by a rename that could replace what appeared in between.
#[cfg(not(windows))]
fn os_rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    no_replace::rename(&no_replace::OsSteps, from, to)
}

/// A rename that never replaces anything, built from steps that each refuse a taken name
/// themselves (F1), so a file made at the target by someone else at any moment is never lost.
/// A change of case on a case-insensitive share (`Report.docx` to `report.docx`), where both
/// names reach one file, goes through a free name in between (O2). Used on every platform but
/// Windows (where `MoveFileExW` does all of this); compiled everywhere so it is tested
/// everywhere.
#[cfg_attr(windows, allow(dead_code))]
mod no_replace {
    use std::io;
    use std::path::{Path, PathBuf};

    use super::FileIdentity;

    /// The steps [`rename`] is made of.
    pub(super) trait Steps {
        /// Renames in one call that answers `AlreadyExists` when `to` is taken; `Unsupported`
        /// where the file system has no such call.
        fn rename_exclusive(&self, from: &Path, to: &Path) -> io::Result<()>;
        /// A second name `to` for the file `from`; `AlreadyExists` when `to` is taken.
        fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()>;
        fn remove_file(&self, path: &Path) -> io::Result<()>;
        /// Makes the empty folder `path`; `AlreadyExists` when something has that name.
        fn create_dir(&self, path: &Path) -> io::Result<()>;
        fn remove_dir(&self, path: &Path) -> io::Result<()>;
        /// A plain rename of the folder `from` onto the empty folder `to`, which it replaces; it
        /// fails when `to` is no longer an empty folder.
        fn rename_onto_empty_dir(&self, from: &Path, to: &Path) -> io::Result<()>;
        /// Whether `path` is a folder (its last name not followed).
        fn is_dir(&self, path: &Path) -> io::Result<bool>;
        /// What `path` reaches (its last name not followed); `None` when nothing does or the
        /// platform cannot say.
        fn identity(&self, path: &Path) -> io::Result<Option<FileIdentity>>;
    }

    /// Renames `from` to `to`; `AlreadyExists` when `to` is another item, whatever happens
    /// meanwhile; `Unsupported` when the file system offers no step that could refuse.
    pub(super) fn rename(steps: &impl Steps, from: &Path, to: &Path) -> io::Result<()> {
        if from != to
            && let Some(source) = steps.identity(from)?
            && steps.identity(to)? == Some(source)
        {
            return rename_same(steps, from, to);
        }
        exclusive(steps, from, to)
    }

    /// One item under two names (a change of case on a case-insensitive share): moved to a free
    /// name, then to `to`, which is free once it has gone. If the second step fails, the item
    /// goes back. The name in between is visible and never swept, so a crash loses nothing.
    fn rename_same(steps: &impl Steps, from: &Path, to: &Path) -> io::Result<()> {
        let name = from
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let between = format!(
            "{name}.sharecraft-renaming-{}",
            uuid::Uuid::new_v4().simple()
        );
        let between = from
            .parent()
            .map_or_else(|| PathBuf::from(&between), |parent| parent.join(&between));
        exclusive(steps, from, &between)?;
        if let Err(e) = exclusive(steps, &between, to) {
            if let Err(back) = exclusive(steps, &between, from) {
                eprintln!("sharecraft-server: a renamed item could not take its name back: {back}");
            }
            return Err(e);
        }
        Ok(())
    }

    /// One rename that refuses a taken name: the platform's own call, else a hard link and the
    /// old name removed (a file), else the name claimed by an empty folder and the folder
    /// renamed onto it (a folder: a rename replaces only an empty folder).
    fn exclusive(steps: &impl Steps, from: &Path, to: &Path) -> io::Result<()> {
        match steps.rename_exclusive(from, to) {
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
            done => return done,
        }
        if steps.is_dir(from)? {
            steps.create_dir(to)?;
            if let Err(e) = steps.rename_onto_empty_dir(from, to) {
                let _ = steps.remove_dir(to);
                return Err(e);
            }
            return Ok(());
        }
        steps.hard_link(from, to)?;
        if let Err(e) = steps.remove_file(from) {
            let _ = steps.remove_file(to);
            return Err(e);
        }
        Ok(())
    }

    /// The steps on the operating system.
    pub(super) struct OsSteps;

    impl Steps for OsSteps {
        fn rename_exclusive(&self, from: &Path, to: &Path) -> io::Result<()> {
            os_rename_exclusive(from, to)
        }

        fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
            std::fs::hard_link(from, to)
        }

        fn remove_file(&self, path: &Path) -> io::Result<()> {
            std::fs::remove_file(path)
        }

        fn create_dir(&self, path: &Path) -> io::Result<()> {
            std::fs::create_dir(path)
        }

        fn remove_dir(&self, path: &Path) -> io::Result<()> {
            std::fs::remove_dir(path)
        }

        fn rename_onto_empty_dir(&self, from: &Path, to: &Path) -> io::Result<()> {
            std::fs::rename(from, to)
        }

        fn is_dir(&self, path: &Path) -> io::Result<bool> {
            Ok(std::fs::symlink_metadata(path)?.file_type().is_dir())
        }

        fn identity(&self, path: &Path) -> io::Result<Option<FileIdentity>> {
            match std::fs::symlink_metadata(path) {
                Ok(meta) => Ok(identity_of(&meta)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        }
    }

    #[cfg(unix)]
    fn identity_of(meta: &std::fs::Metadata) -> Option<FileIdentity> {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }

    #[cfg(not(unix))]
    fn identity_of(_meta: &std::fs::Metadata) -> Option<FileIdentity> {
        None
    }

    /// `renameat2(AT_FDCWD, from, AT_FDCWD, to, RENAME_NOREPLACE)`: the kernel refuses a taken
    /// name (`EEXIST`) in the same step as the rename. A file system without it answers
    /// `EINVAL` (or the kernel `ENOSYS`), given as `Unsupported`.
    #[cfg(target_os = "linux")]
    #[allow(unsafe_code)]
    fn os_rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
        use std::ffi::{CString, c_char, c_int, c_uint};
        use std::os::unix::ffi::OsStrExt;

        unsafe extern "C" {
            fn renameat2(
                olddirfd: c_int,
                oldpath: *const c_char,
                newdirfd: c_int,
                newpath: *const c_char,
                flags: c_uint,
            ) -> c_int;
        }
        const AT_FDCWD: c_int = -100;
        const RENAME_NOREPLACE: c_uint = 1;
        const EINVAL: i32 = 22;
        const ENOSYS: i32 = 38;
        const EOPNOTSUPP: i32 = 95;

        let refused = || io::Error::new(io::ErrorKind::PermissionDenied, "path refused");
        let from = CString::new(from.as_os_str().as_bytes()).map_err(|_| refused())?;
        let to = CString::new(to.as_os_str().as_bytes()).map_err(|_| refused())?;
        // SAFETY: both paths are NUL-ended C strings that outlive the call; the flag asks only
        // that a taken name be refused.
        let done = unsafe {
            renameat2(
                AT_FDCWD,
                from.as_ptr(),
                AT_FDCWD,
                to.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        if done == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(EINVAL | ENOSYS | EOPNOTSUPP) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no rename that refuses a taken name",
            )),
            _ => Err(error),
        }
    }

    /// Elsewhere no one call: the hard link or the claimed folder.
    #[cfg(not(target_os = "linux"))]
    fn os_rename_exclusive(_from: &Path, _to: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no rename that refuses a taken name",
        ))
    }

    #[cfg(test)]
    #[allow(clippy::expect_used)]
    mod tests {
        use std::cell::RefCell;
        use std::collections::HashMap;

        use super::*;

        /// A folder tree in memory: case-insensitive or not, with or without the one-call
        /// rename and hard links, and someone who takes a name at a chosen step.
        #[derive(Default)]
        struct Model {
            /// Key (the path, lower case when case-insensitive) to (name as given, object, folder).
            items: RefCell<HashMap<String, (String, u64, bool)>>,
            next: RefCell<u64>,
            case_insensitive: bool,
            no_exclusive: bool,
            no_links: bool,
            /// Someone makes a file at this path just before the next step that names it.
            racer: RefCell<Option<String>>,
        }

        impl Model {
            fn key(&self, path: &Path) -> String {
                let text = path.to_string_lossy().replace('\\', "/");
                if self.case_insensitive {
                    text.to_lowercase()
                } else {
                    text
                }
            }

            fn put(&self, path: &str, dir: bool) {
                let mut next = self.next.borrow_mut();
                *next += 1;
                let key = self.key(Path::new(path));
                self.items
                    .borrow_mut()
                    .insert(key, (path.to_owned(), *next, dir));
            }

            fn race(&self, to: &Path) {
                let wanted = self.racer.borrow().clone();
                if wanted.is_some_and(|w| self.key(Path::new(&w)) == self.key(to)) {
                    self.racer.borrow_mut().take();
                    self.put(&to.to_string_lossy(), false);
                    let key = self.key(to);
                    if let Some(item) = self.items.borrow_mut().get_mut(&key) {
                        item.1 = 999;
                    }
                }
            }

            fn taken(&self, path: &Path) -> io::Result<()> {
                if self.items.borrow().contains_key(&self.key(path)) {
                    Err(io::Error::new(io::ErrorKind::AlreadyExists, "taken"))
                } else {
                    Ok(())
                }
            }

            fn missing() -> io::Error {
                io::Error::new(io::ErrorKind::NotFound, "missing")
            }

            /// The names there, as given.
            fn names(&self) -> Vec<String> {
                let mut names: Vec<String> =
                    self.items.borrow().values().map(|v| v.0.clone()).collect();
                names.sort();
                names
            }

            fn object(&self, path: &str) -> Option<u64> {
                self.items
                    .borrow()
                    .get(&self.key(Path::new(path)))
                    .map(|v| v.1)
            }

            fn move_item(&self, from: &Path, to: &Path) -> io::Result<()> {
                let item = self
                    .items
                    .borrow_mut()
                    .remove(&self.key(from))
                    .ok_or_else(Self::missing)?;
                self.items.borrow_mut().insert(
                    self.key(to),
                    (to.to_string_lossy().into_owned(), item.1, item.2),
                );
                Ok(())
            }
        }

        impl Steps for Model {
            fn rename_exclusive(&self, from: &Path, to: &Path) -> io::Result<()> {
                if self.no_exclusive {
                    return Err(io::Error::new(io::ErrorKind::Unsupported, "no"));
                }
                self.race(to);
                self.taken(to)?;
                self.move_item(from, to)
            }

            fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
                if self.no_links {
                    return Err(io::Error::new(io::ErrorKind::Unsupported, "no links"));
                }
                self.race(to);
                self.taken(to)?;
                let item = self
                    .items
                    .borrow()
                    .get(&self.key(from))
                    .cloned()
                    .ok_or_else(Self::missing)?;
                self.items.borrow_mut().insert(
                    self.key(to),
                    (to.to_string_lossy().into_owned(), item.1, item.2),
                );
                Ok(())
            }

            fn remove_file(&self, path: &Path) -> io::Result<()> {
                self.items
                    .borrow_mut()
                    .remove(&self.key(path))
                    .map(|_| ())
                    .ok_or_else(Self::missing)
            }

            fn create_dir(&self, path: &Path) -> io::Result<()> {
                self.race(path);
                self.taken(path)?;
                self.put(&path.to_string_lossy(), true);
                Ok(())
            }

            fn remove_dir(&self, path: &Path) -> io::Result<()> {
                self.remove_file(path)
            }

            fn rename_onto_empty_dir(&self, from: &Path, to: &Path) -> io::Result<()> {
                match self.items.borrow().get(&self.key(to)) {
                    Some((_, _, true)) => {}
                    _ => return Err(io::Error::other("not an empty folder")),
                }
                self.items.borrow_mut().remove(&self.key(to));
                self.move_item(from, to)
            }

            fn is_dir(&self, path: &Path) -> io::Result<bool> {
                self.items
                    .borrow()
                    .get(&self.key(path))
                    .map(|v| v.2)
                    .ok_or_else(Self::missing)
            }

            fn identity(&self, path: &Path) -> io::Result<Option<FileIdentity>> {
                Ok(self
                    .object(&path.to_string_lossy())
                    .map(|inode| FileIdentity { device: 1, inode }))
            }
        }

        fn kinds() -> Vec<Model> {
            [(false, false), (true, false)]
                .into_iter()
                .map(|(no_exclusive, case_insensitive)| Model {
                    no_exclusive,
                    case_insensitive,
                    ..Model::default()
                })
                .collect()
        }

        #[test]
        fn a_name_taken_meanwhile_is_never_replaced() {
            for model in kinds() {
                model.put("s/a.txt", false);
                *model.racer.borrow_mut() = Some("s/b.txt".to_owned());
                let error = rename(&model, Path::new("s/a.txt"), Path::new("s/b.txt"))
                    .expect_err("refused");
                assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
                assert_eq!(
                    model.object("s/b.txt"),
                    Some(999),
                    "the racer's file is kept"
                );
                assert!(model.object("s/a.txt").is_some(), "ours stays where it was");
            }
        }

        #[test]
        fn a_taken_name_is_refused() {
            for model in kinds() {
                model.put("s/a.txt", false);
                model.put("s/b.txt", false);
                let error = rename(&model, Path::new("s/a.txt"), Path::new("s/b.txt"))
                    .expect_err("refused");
                assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
                assert_eq!(model.names(), ["s/a.txt", "s/b.txt"]);
            }
        }

        #[test]
        fn a_free_name_is_taken() {
            for model in kinds() {
                model.put("s/a.txt", false);
                model.put("s/F", true);
                rename(&model, Path::new("s/a.txt"), Path::new("s/b.txt")).expect("file");
                rename(&model, Path::new("s/F"), Path::new("s/G")).expect("folder");
                assert_eq!(model.names(), ["s/G", "s/b.txt"]);
            }
        }

        #[test]
        fn a_folder_whose_name_is_taken_meanwhile_is_refused() {
            let model = Model {
                no_exclusive: true,
                ..Model::default()
            };
            model.put("s/F", true);
            *model.racer.borrow_mut() = Some("s/G".to_owned());
            let error = rename(&model, Path::new("s/F"), Path::new("s/G")).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(model.object("s/G"), Some(999));
        }

        #[test]
        fn without_a_refusing_step_nothing_is_renamed() {
            let model = Model {
                no_exclusive: true,
                no_links: true,
                ..Model::default()
            };
            model.put("s/a.txt", false);
            let error =
                rename(&model, Path::new("s/a.txt"), Path::new("s/b.txt")).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert_eq!(model.names(), ["s/a.txt"]);
        }

        #[test]
        fn a_change_of_case_on_a_case_insensitive_share_renames_the_file() {
            for no_exclusive in [false, true] {
                let model = Model {
                    case_insensitive: true,
                    no_exclusive,
                    ..Model::default()
                };
                model.put("s/Report.docx", false);
                let object = model.object("s/Report.docx");
                rename(
                    &model,
                    Path::new("s/Report.docx"),
                    Path::new("s/report.docx"),
                )
                .expect("renamed");
                assert_eq!(model.names(), ["s/report.docx"]);
                assert_eq!(model.object("s/report.docx"), object, "the same file");
            }
        }

        #[test]
        fn a_change_of_case_whose_name_is_taken_meanwhile_goes_back() {
            let model = Model {
                case_insensitive: true,
                ..Model::default()
            };
            model.put("s/Report.docx", false);
            *model.racer.borrow_mut() = Some("s/report.docx".to_owned());
            let error = rename(
                &model,
                Path::new("s/Report.docx"),
                Path::new("s/report.docx"),
            )
            .expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            // The racer's file holds the name; ours keeps the visible name in between.
            assert_eq!(model.object("s/report.docx"), Some(999));
            assert_eq!(model.names().len(), 2, "{:?}", model.names());
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn os_set_hidden(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
    };
    let path = wide(path);
    // SAFETY: the path is NUL-ended and outlives both calls.
    let now = unsafe { GetFileAttributesW(path.as_ptr()) };
    if now == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above.
    let done = unsafe { SetFileAttributesW(path.as_ptr(), now | FILE_ATTRIBUTE_HIDDEN) };
    if done == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn os_set_hidden(path: &Path) -> io::Result<()> {
    fs::symlink_metadata(path).map(|_| ())
}

/// On Unix the device and inode numbers.
#[cfg(unix)]
fn os_identity(path: &Path) -> io::Result<Option<FileIdentity>> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path)?;
    Ok(Some(FileIdentity {
        device: meta.dev(),
        inode: meta.ino(),
    }))
}

/// Elsewhere none: Windows canonical paths already come back in on-disk case, and its file
/// index is not stable on every file system (and reading it needs unsafe code).
#[cfg(not(unix))]
fn os_identity(_path: &Path) -> io::Result<Option<FileIdentity>> {
    Ok(None)
}

fn canonical_within(approved_root: &Path, path: &Path) -> io::Result<PathBuf> {
    let canonical_root = fs::canonicalize(approved_root)?;
    let canonical_path = fs::canonicalize(path)?;
    let root = canonical_share_path(&canonical_root)?;
    let candidate = canonical_share_path(&canonical_path)?;
    if candidate.is_within(&root) {
        Ok(canonical_path)
    } else {
        Err(path_refused())
    }
}

/// Converts an operating-system canonical path to the typed representation used for share
/// containment. Windows canonicalisation adds a device prefix, which is safe to remove only
/// after the operating system has resolved the path.
pub fn canonical_share_path(path: &Path) -> io::Result<SharePath> {
    let text = path.to_str().ok_or_else(path_refused)?;
    let normal = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        text.to_string()
    };
    SharePath::parse(&normal).map_err(|_| path_refused())
}

fn path_refused() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "path refused")
}

fn kind(meta: &fs::Metadata) -> FsKind {
    let kind = meta.file_type();
    if kind.is_symlink() {
        FsKind::Link
    } else if kind.is_file() {
        FsKind::File
    } else if kind.is_dir() {
        FsKind::Dir
    } else {
        FsKind::Other
    }
}

fn modified_ns(meta: &fs::Metadata) -> i64 {
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    match modified.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => {
            let magnitude = i64::try_from(before.duration().as_nanos()).unwrap_or(i64::MAX);
            magnitude.saturating_neg()
        }
    }
}

#[cfg(windows)]
fn attributes(meta: &fs::Metadata) -> u32 {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes()
}

#[cfg(not(windows))]
fn attributes(_meta: &fs::Metadata) -> u32 {
    0
}

/// Shared file-share read state.
pub struct Shares {
    fs: RwLock<Arc<dyn ShareFs>>,
    read: Arc<tokio::sync::Semaphore>,
    flights: Arc<Mutex<HashMap<NodeId, Arc<tokio::sync::Mutex<()>>>>>,
    offline_until: Mutex<HashMap<NodeId, Instant>>,
    read_wait: RwLock<Duration>,
    operation_timeout: RwLock<Duration>,
    cache_max_bytes_for_tests: Mutex<Option<u64>>,
    listing_progress: Mutex<HashMap<NodeId, Arc<AtomicUsize>>>,
    lookups: Arc<tokio::sync::Semaphore>,
    listing_took_for_tests: Mutex<Option<Duration>>,
}

/// How many canonical-path lookups a connect may have in flight across the whole server. A
/// lookup holds its permit for its whole blocking call, also after its caller stopped waiting,
/// so a hung share server can never tie up more than this many blocking threads.
pub const SHARE_LOOKUPS: usize = 8;

impl Default for Shares {
    fn default() -> Self {
        Self::new(Arc::new(OsFs))
    }
}

impl Shares {
    /// Makes share state around a file-system implementation.
    #[must_use]
    pub fn new(fs: Arc<dyn ShareFs>) -> Self {
        Self {
            fs: RwLock::new(fs),
            read: Arc::new(tokio::sync::Semaphore::new(crate::external::SHARE_READS)),
            flights: Arc::new(Mutex::new(HashMap::new())),
            offline_until: Mutex::new(HashMap::new()),
            read_wait: RwLock::new(crate::external::READ_WAIT),
            operation_timeout: RwLock::new(crate::external::OPERATION_WAIT),
            cache_max_bytes_for_tests: Mutex::new(None),
            listing_progress: Mutex::new(HashMap::new()),
            lookups: Arc::new(tokio::sync::Semaphore::new(SHARE_LOOKUPS)),
            listing_took_for_tests: Mutex::new(None),
        }
    }

    /// The server-wide bound on canonical-path lookups in flight; see [`SHARE_LOOKUPS`].
    #[must_use]
    pub fn lookups(&self) -> Arc<tokio::sync::Semaphore> {
        Arc::clone(&self.lookups)
    }

    /// The current file-system implementation.
    #[must_use]
    pub fn fs(&self) -> Arc<dyn ShareFs> {
        self.fs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replaces the file-system implementation. Used by tests.
    pub fn set_fs(&self, fs: Arc<dyn ShareFs>) {
        *self
            .fs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = fs;
    }

    /// Files accepted so far by a share listing currently in progress.
    #[must_use]
    pub fn listing_progress(&self, library: NodeId) -> Option<usize> {
        self.listing_progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&library)
            .map(|count| count.load(Ordering::SeqCst))
    }

    fn begin_listing(&self, library: NodeId) -> ListingProgress<'_> {
        let count = Arc::new(AtomicUsize::new(0));
        self.listing_progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(library, Arc::clone(&count));
        ListingProgress {
            owner: self,
            library,
            count,
        }
    }

    /// Takes the single-flight turn for one external node. Its map entry disappears when the
    /// last holder or waiter drops, including when a request is cancelled.
    pub(crate) async fn flight(&self, node: NodeId) -> Flight {
        let lock = {
            let mut flights = self
                .flights
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(
                flights
                    .entry(node)
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        let mut flight = Flight {
            node,
            lock,
            guard: None,
            flights: Arc::clone(&self.flights),
        };
        flight.guard = Some(Arc::clone(&flight.lock).lock_owned().await);
        flight
    }

    /// [`Shares::flight`], waited for no longer than a read turn is; `None` if it did not come
    /// free in time (a read of the node, perhaps stuck in the operating system, holds it).
    pub(crate) async fn flight_within(&self, node: NodeId) -> Option<Flight> {
        let wait = *self
            .read_wait
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tokio::time::timeout(wait, self.flight(node)).await.ok()
    }

    pub(crate) async fn read_turn(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let wait = *self
            .read_wait
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tokio::time::timeout(wait, Arc::clone(&self.read).acquire_owned())
            .await
            .ok()
            .and_then(Result::ok)
    }

    pub(crate) fn offline(&self, library: NodeId) -> bool {
        let now = Instant::now();
        let mut offline = self
            .offline_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        offline.retain(|_, until| *until > now);
        offline.get(&library).is_some_and(|until| *until > now)
    }

    pub(crate) fn mark_offline(&self, library: NodeId, for_time: Duration) {
        self.offline_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(library, Instant::now() + for_time);
    }

    pub(crate) fn operation_timeout(&self) -> Duration {
        *self
            .operation_timeout
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn cache_max_bytes(&self, configured: u64) -> u64 {
        self.cache_max_bytes_for_tests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .unwrap_or(configured)
    }

    /// Sets the Busy wait without changing its 20-second production default.
    #[doc(hidden)]
    pub fn set_read_wait(&self, wait: Duration) {
        *self
            .read_wait
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = wait;
    }

    /// Sets the caller-side share operation deadline without changing its 30-second production
    /// default. Safe Rust cannot cancel a blocked operating-system read: up to four stuck OS
    /// operations can therefore occupy the read permits until the OS releases them. Cancelling
    /// those operations would require unsafe code or a new crate.
    #[doc(hidden)]
    pub fn set_operation_timeout(&self, timeout: Duration) {
        *self
            .operation_timeout
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = timeout;
    }

    /// Overrides cache accounting for integration tests without relaxing persisted settings.
    #[doc(hidden)]
    pub fn set_cache_max_bytes_for_tests(&self, bytes: u64) {
        *self
            .cache_max_bytes_for_tests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(bytes);
    }

    /// Makes every later share listing report that it took `took`, whatever it really took, so
    /// tests can drive the spacing after a slow listing without waiting that long.
    #[doc(hidden)]
    pub fn set_listing_took_for_tests(&self, took: Duration) {
        *self
            .listing_took_for_tests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(took);
    }

    /// How long a listing that really took `took` is taken to have lasted.
    fn listing_took(&self, took: Duration) -> Duration {
        self.listing_took_for_tests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .unwrap_or(took)
    }

    /// Number of node-flight entries. Used to prove cancellation cleanup in integration tests.
    #[doc(hidden)]
    pub fn flight_count_for_tests(&self) -> usize {
        self.flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Reports the node-flight references so integration tests can observe a queued waiter.
    #[doc(hidden)]
    pub fn flight_references_for_tests(&self, node: NodeId) -> usize {
        self.flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&node)
            .map_or(0, Arc::strong_count)
    }
}

struct ListingProgress<'a> {
    owner: &'a Shares,
    library: NodeId,
    count: Arc<AtomicUsize>,
}

impl ListingProgress<'_> {
    fn counter(&self) -> &AtomicUsize {
        &self.count
    }
}

impl Drop for ListingProgress<'_> {
    fn drop(&mut self) {
        let mut progress = self
            .owner
            .listing_progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if progress
            .get(&self.library)
            .is_some_and(|current| Arc::ptr_eq(current, &self.count))
        {
            progress.remove(&self.library);
        }
    }
}

pub(crate) struct Flight {
    node: NodeId,
    lock: Arc<tokio::sync::Mutex<()>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    flights: Arc<Mutex<HashMap<NodeId, Arc<tokio::sync::Mutex<()>>>>>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.guard.take();
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if Arc::strong_count(&self.lock) == 2
            && flights
                .get(&self.node)
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.lock))
        {
            flights.remove(&self.node);
        }
    }
}

/// Limits applied to one complete listing.
pub struct ListLimits {
    pub max_files: usize,
    pub max_time: Duration,
    pub at_once: usize,
    pub max_depth: usize,
}

/// A complete, safe listing of one share root.
#[derive(Debug)]
pub struct ShareListing {
    pub entries: Vec<TreeEntry>,
    pub hidden: Hidden,
    pub unreadable: Vec<String>,
    pub temps: Vec<(String, i64)>,
    pub took: Duration,
}

/// Why a complete listing could not be produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListError {
    Unreachable,
    Denied,
    NotAFolder,
    TooManyFiles(usize),
    TooSlow,
    TooDeep,
    /// The library is being disconnected; the walk gave up.
    Stopped,
}

/// How often a listing waiting for a folder looks whether it was asked to stop.
const STOP_POLL: Duration = Duration::from_millis(50);

/// A connected file share as a storage source.
pub(crate) struct ShareSource;

impl StorageSource for ShareSource {
    type Seen = ();

    fn content(&self) -> ContentMode {
        ContentMode::External
    }

    async fn look(
        &self,
        state: &AppState,
        config: &SourceConfig,
        status: &SourceStatus,
        _dirty: bool,
    ) -> Result<Look<Self::Seen>, SyncError> {
        // A listing that found nothing to change records only that it looked.
        let listed_before = status.last_synced_at.is_some() || status.last_checked_at.is_some();
        if listed_before {
            // A library still waiting to become read and write (one whose first settling was
            // cut off by a restart) settles with the size its last listing counted.
            crate::share_switch::settle(state, config.library).await;
        }
        let settings = state.db().share_settings().await.map_err(database_failed)?;
        let location = config.location.as_deref().ok_or_else(not_approved)?;
        let root = SharePath::parse(location).map_err(|_| not_approved())?;
        let approved = approved_root(&root, &settings.roots).ok_or_else(not_approved)?;
        let limits = ListLimits {
            max_files: settings.max_files,
            max_time: Duration::from_secs(settings.list_seconds),
            at_once: 4,
            max_depth: 100,
        };
        signed_in(state, &root).await?;
        let progress = state.shares().begin_listing(config.library);
        let library = config.library;
        let stopped = || state.sources().is_stopping(library);
        let list = || {
            list_share_progress(
                state.shares().fs(),
                approved,
                &root,
                &limits,
                Some(progress.counter()),
                Some(&stopped),
            )
        };
        let mut listed = list().await;
        // A refusal with a stored login may be a connection gone stale (the server restarted,
        // the session timed out): sign in again once, then list once more, then report.
        if matches!(listed, Err(ListError::Denied)) && signed_in_again(state, &root).await? {
            listed = list().await;
        }
        drop(progress);
        let mut listed = listed.map_err(|error| listing_failed(error, &settings))?;
        // An item's name on the share is its path there (D153): the queue sends to it, and a
        // queued change protects the item by it. Read and write only: a read-only listing keeps
        // finding outside renames by content, and the switch back to read-only forgets the
        // names (`Db::forget_share_paths`).
        if config.mode == records::SourceMode::ReadWrite {
            for entry in &mut listed.entries {
                entry.remote_id = Some(entry.path.clone());
            }
        }

        // A folder that shows nothing at all while the library holds items is far more often
        // an unmounted mount point (an empty local folder) or a share that came back empty
        // than a folder whose every file was deleted: nothing is removed on its word.
        if listed.entries.is_empty()
            && listed.unreadable.is_empty()
            && listed.hidden.total() == 0
            && !state
                .db()
                .source_items(config.library)
                .await
                .map_err(database_failed)?
                .is_empty()
        {
            return Err(SyncError::Failed(EMPTY_LISTING.to_owned()));
        }

        let mut protected = HashSet::new();
        if !listed.unreadable.is_empty() {
            let known = state
                .db()
                .source_items(config.library)
                .await
                .map_err(database_failed)?;
            for item in known {
                let protected_by_unreadable = listed.unreadable.iter().any(|folder| {
                    item.repository_path == *folder
                        || item
                            .repository_path
                            .strip_prefix(folder)
                            .is_some_and(|tail| tail.starts_with('/'))
                });
                if !protected_by_unreadable {
                    continue;
                }
                protected.insert(item.node);
                if listed
                    .entries
                    .iter()
                    .any(|entry| entry.path == item.repository_path)
                {
                    continue;
                }
                listed.entries.push(TreeEntry {
                    path: item.repository_path,
                    kind: if item.blob_sha.is_some() {
                        EntryKind::File
                    } else {
                        EntryKind::Dir
                    },
                    sha: item.blob_sha.unwrap_or_default(),
                    size: u64::try_from(item.size).unwrap_or(0),
                    remote_id: item.remote_id,
                });
            }
            listed
                .entries
                .sort_by(|left, right| left.path.cmp(&right.path));
        }

        if !listed_before {
            crate::share_switch::settle_after_first_listing(state, config.library).await;
        }

        if config.mode == records::SourceMode::ReadWrite {
            // The share answered the whole listing: a library away because it could not be
            // reached (or refused the sign-in) is back at once, and its changes flow.
            crate::write_queue::back_after_read(
                state,
                library,
                crate::write_queue::QueueKind::FileShare,
            )
            .await;
            // ShareCraft's own temporary files left by a crash are removed once stale.
            let conn = crate::share_write::ShareConn {
                library,
                root: root.to_path_buf(),
                fs: state.shares().fs(),
            };
            crate::share_write::sweep_these(
                &conn,
                std::mem::take(&mut listed.temps),
                state.config().share_temp_stale,
            )
            .await;
        }

        Ok(Look::Listing(Box::new(Listing {
            entries: listed.entries,
            protected,
            bookmark: String::new(),
            etag: None,
            credit: None,
            hidden: listed.hidden,
            took: state.shares().listing_took(listed.took),
            modified: HashMap::new(),
            gone: HashSet::new(),
            seen: (),
        })))
    }

    async fn list(
        &self,
        _state: &AppState,
        _listing: &mut Listing<Self::Seen>,
    ) -> Result<(), SyncError> {
        Ok(())
    }

    async fn caps(&self, state: &AppState) -> Result<SourceCaps, SyncError> {
        let settings = state.db().share_settings().await.map_err(database_failed)?;
        Ok(SourceCaps {
            max_files: settings.max_files,
            max_bytes: None,
        })
    }

    async fn fetch(
        &self,
        _state: &AppState,
        _config: &SourceConfig,
        _listing: &Listing<Self::Seen>,
        _caps: SourceCaps,
        _needed: &HashMap<String, u64>,
    ) -> Result<HashMap<String, Held>, SyncError> {
        Ok(HashMap::new())
    }
}

/// Signs in to the share of `root` with its server's stored login, if it has one.
///
/// # Errors
/// The library's plain error: a refused login stops it until an administrator sets the login
/// again (so a wrong password is not tried over and over); anything else is tried again later.
pub(crate) async fn signed_in(state: &AppState, root: &SharePath) -> Result<(), SyncError> {
    state
        .share_logins()
        .ensure(state, root)
        .await
        .map_err(|failure| login_failed(failure, root))
}

/// After a refusal: when the server of `root` has a stored login, drops the connection to its
/// share and signs in again, answering `true` (read once more). `false` when there is no
/// stored login, so the refusal stands.
///
/// # Errors
/// As [`signed_in`].
pub(crate) async fn signed_in_again(state: &AppState, root: &SharePath) -> Result<bool, SyncError> {
    let (Some(server), Some(remote)) = (root.server(), crate::share_login::remote_of(root)) else {
        return Ok(false);
    };
    let has_login = state
        .db()
        .share_login(&server)
        .await
        .map_err(database_failed)?
        .is_some();
    if !has_login {
        return Ok(false);
    }
    state.share_logins().invalidate(state, &remote).await;
    signed_in(state, root).await?;
    Ok(true)
}

fn login_failed(failure: crate::share_login::LoginFailure, root: &SharePath) -> SyncError {
    use crate::share_login::LoginFailure;
    let server = root.server().unwrap_or_default();
    let message = crate::share_login::failure_sentence(failure, &server);
    match failure {
        LoginFailure::Refused | LoginFailure::SecretLost => SyncError::NotConnected(message),
        LoginFailure::Conflict
        | LoginFailure::Unreachable
        | LoginFailure::SecretStoreUnavailable
        | LoginFailure::Other(_) => SyncError::Failed(message),
    }
}

/// The failure recorded when a listing finds nothing at all while the library holds items.
pub const EMPTY_LISTING: &str = "The folder is empty or not mounted; nothing was removed.";

fn not_approved() -> SyncError {
    SyncError::NotConnected(
        "This folder is no longer approved for ShareCraft. An administrator can approve it again."
            .to_owned(),
    )
}

fn database_failed(error: impl std::fmt::Display) -> SyncError {
    eprintln!("sharecraft-server: database failure: {error}");
    SyncError::Failed("The database could not be read, so nothing was changed.".to_owned())
}

fn listing_failed(error: ListError, settings: &records::ShareSettings) -> SyncError {
    let message = match error {
        ListError::Denied => {
            "The server's account may not read this folder, so nothing was changed.".to_owned()
        }
        ListError::TooManyFiles(_) => format!(
            "The folder holds more than {} files, the most this server shows for one library, so nothing was changed.",
            settings.max_files
        ),
        ListError::TooSlow => format!(
            "Listing the folder took longer than {} seconds, so nothing was changed.",
            settings.list_seconds
        ),
        ListError::Stopped => {
            "The library is being disconnected, so its listing stopped and nothing was changed."
                .to_owned()
        }
        ListError::Unreachable | ListError::NotAFolder | ListError::TooDeep => {
            "The share could not be reached, so nothing was changed.".to_owned()
        }
    };
    SyncError::Failed(message)
}

/// Maps an operating-system listing failure to a stable category.
#[must_use]
pub fn kind_of_failure(error: &io::Error) -> ListError {
    match error.kind() {
        io::ErrorKind::PermissionDenied => ListError::Denied,
        _ => ListError::Unreachable,
    }
}

struct FolderAnswer {
    relative: String,
    path: PathBuf,
    depth: usize,
    root: bool,
    answer: io::Result<Vec<FsEntry>>,
}

fn blocking_permits() -> &'static Arc<tokio::sync::Semaphore> {
    static PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    PERMITS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4)))
}

/// Walks a share breadth first on blocking threads and returns only a complete listing.
pub async fn list_share(
    fs: Arc<dyn ShareFs>,
    approved_root: &SharePath,
    root: &SharePath,
    limits: &ListLimits,
) -> Result<ShareListing, ListError> {
    list_share_progress(fs, approved_root, root, limits, None, None).await
}

/// [`list_share`], counting accepted files in `progress`, and giving up with
/// [`ListError::Stopped`] before any further folder is read once `stopped` answers `true`.
async fn list_share_progress(
    fs: Arc<dyn ShareFs>,
    approved_root: &SharePath,
    root: &SharePath,
    limits: &ListLimits,
    progress: Option<&AtomicUsize>,
    stopped: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<ShareListing, ListError> {
    let stop_asked = || stopped.is_some_and(|stopped| stopped());
    let started = Instant::now();
    let deadline = started.checked_add(limits.max_time).unwrap_or(started);
    let budget = FsBudget::new(limits.max_files, deadline);
    let approved_path = approved_root.to_path_buf();
    let root_path = root.to_path_buf();
    let stat_fs = Arc::clone(&fs);
    let stat_approved = approved_path.clone();
    let stat_path = root_path.clone();
    let stat_permit =
        unless_stopped(acquire_permit(started, limits.max_time), &stop_asked).await??;
    let stat = unless_stopped(
        wait_for(
            started,
            limits.max_time,
            tokio::task::spawn_blocking(move || {
                let _permit = stat_permit;
                stat_fs.stat(&stat_approved, &stat_path)
            }),
        ),
        &stop_asked,
    )
    .await??;
    let stat = stat.map_err(|error| kind_of_failure(&error))?;
    if stat.kind != FsKind::Dir {
        return Err(ListError::NotAFolder);
    }

    let mut queue = VecDeque::from([(root_path, String::new(), 0_usize, true)]);
    let mut entries = Vec::new();
    let mut hidden = Hidden::default();
    let mut unreadable = Vec::new();
    let mut temps = Vec::new();
    let at_once = limits.at_once.max(1);

    while !queue.is_empty() {
        if stop_asked() {
            return Err(ListError::Stopped);
        }
        if started.elapsed() > limits.max_time {
            return Err(ListError::TooSlow);
        }
        let mut turns = JoinSet::new();
        for _ in 0..at_once {
            let Some((path, relative, depth, root)) = queue.pop_front() else {
                break;
            };
            let permit =
                unless_stopped(acquire_permit(started, limits.max_time), &stop_asked).await??;
            let turn_fs = Arc::clone(&fs);
            let turn_approved = approved_path.clone();
            let turn_budget = budget.clone();
            turns.spawn_blocking(move || FolderAnswer {
                answer: {
                    let _permit = permit;
                    turn_fs.list(&turn_approved, &path, &turn_budget)
                },
                path,
                relative,
                depth,
                root,
            });
        }

        while !turns.is_empty() {
            // Waited for in short steps, so a stop is noticed while a slow folder is read.
            let joined = loop {
                if stop_asked() {
                    return Err(ListError::Stopped);
                }
                let remaining = limits.max_time.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(ListError::TooSlow);
                }
                if let Ok(joined) =
                    tokio::time::timeout(remaining.min(STOP_POLL), turns.join_next()).await
                {
                    break joined;
                }
            };
            let Some(joined) = joined else {
                break;
            };
            let folder = joined.map_err(|_| ListError::Unreachable)?;
            let children = match folder.answer {
                Ok(children) => children,
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    return Err(ListError::TooSlow);
                }
                Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
                    return Err(ListError::TooManyFiles(limits.max_files.saturating_add(1)));
                }
                Err(error) if folder.root => {
                    if error.kind() == io::ErrorKind::NotADirectory {
                        return Err(ListError::NotAFolder);
                    }
                    return Err(kind_of_failure(&error));
                }
                Err(error) if is_path_refusal(&error) => {
                    hidden.symlinks = hidden.symlinks.saturating_add(1);
                    continue;
                }
                Err(_) => {
                    hidden.unreadable = hidden.unreadable.saturating_add(1);
                    unreadable.push(folder.relative);
                    continue;
                }
            };

            for child in children {
                if started.elapsed() > limits.max_time {
                    return Err(ListError::TooSlow);
                }
                let Some(name) = child.name else {
                    hidden.unnameable = hidden.unnameable.saturating_add(1);
                    continue;
                };
                let relative = if folder.relative.is_empty() {
                    name.clone()
                } else {
                    format!("{}/{name}", folder.relative)
                };
                if reserved_name(&name) || crate::share_write::is_ours(&name) {
                    let lower = name.to_ascii_lowercase();
                    if (lower.starts_with(".sharecraft-tmp-")
                        || lower.starts_with(".sharecraft-write-check-"))
                        && child.kind == FsKind::File
                    {
                        temps.push((relative, child.mtime_ns));
                    }
                    continue;
                }
                if child.kind == FsKind::Other {
                    continue;
                }
                if child.kind == FsKind::Link {
                    hidden.symlinks = hidden.symlinks.saturating_add(1);
                    continue;
                }
                if child.attributes & (HIDDEN_ATTRIBUTE | SYSTEM_ATTRIBUTE) != 0
                    || hidden_by_default(&name)
                {
                    hidden.system = hidden.system.saturating_add(1);
                    continue;
                }
                if child.kind == FsKind::File && child.attributes & OFFLINE_ATTRIBUTES != 0 {
                    hidden.offline = hidden.offline.saturating_add(1);
                    continue;
                }
                if !windows_safe_name(&name) {
                    hidden.unnameable = hidden.unnameable.saturating_add(1);
                    continue;
                }
                if relative.chars().count() > MAX_RELATIVE_CHARS {
                    hidden.too_long = hidden.too_long.saturating_add(1);
                    continue;
                }
                let depth = folder.depth.saturating_add(1);
                if depth > limits.max_depth {
                    return Err(ListError::TooDeep);
                }
                match child.kind {
                    FsKind::File => {
                        entries.push(TreeEntry {
                            path: relative,
                            kind: EntryKind::File,
                            sha: external_tag(child.size, child.mtime_ns),
                            size: child.size,
                            remote_id: None,
                        });
                        if let Some(progress) = progress {
                            progress.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    FsKind::Dir => {
                        entries.push(TreeEntry {
                            path: relative.clone(),
                            kind: EntryKind::Dir,
                            sha: String::new(),
                            size: 0,
                            remote_id: None,
                        });
                        queue.push_back((folder.path.join(name), relative, depth, false));
                    }
                    FsKind::Link | FsKind::Other => {}
                }
            }
        }
    }

    entries.sort_by(|left, right| left.path.cmp(&right.path));
    unreadable.sort();
    temps.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(ShareListing {
        entries,
        hidden,
        unreadable,
        temps,
        took: started.elapsed(),
    })
}

/// Waits for `future`, looking every [`STOP_POLL`] whether the listing was asked to stop; then
/// [`ListError::Stopped`] (the future is dropped; a blocking call it started finishes on its
/// own thread).
async fn unless_stopped<F: std::future::Future>(
    future: F,
    stop_asked: &impl Fn() -> bool,
) -> Result<F::Output, ListError> {
    tokio::pin!(future);
    loop {
        if stop_asked() {
            return Err(ListError::Stopped);
        }
        if let Ok(output) = tokio::time::timeout(STOP_POLL, &mut future).await {
            return Ok(output);
        }
    }
}

async fn acquire_permit(
    started: Instant,
    maximum: Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit, ListError> {
    let remaining = maximum.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(ListError::TooSlow);
    }
    tokio::time::timeout(remaining, Arc::clone(blocking_permits()).acquire_owned())
        .await
        .map_err(|_| ListError::TooSlow)?
        .map_err(|_| ListError::Unreachable)
}

fn is_path_refusal(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied && error.to_string() == "path refused"
}

async fn wait_for<T>(
    started: Instant,
    maximum: Duration,
    task: tokio::task::JoinHandle<io::Result<T>>,
) -> Result<io::Result<T>, ListError> {
    let remaining = maximum.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(ListError::TooSlow);
    }
    tokio::time::timeout(remaining, task)
        .await
        .map_err(|_| ListError::TooSlow)?
        .map_err(|_| ListError::Unreachable)
}
