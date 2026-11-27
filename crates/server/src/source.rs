//! The source-independent seam used by connected-library synchronisation.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use collab_core::ids::NodeId;
use records::{SourceConfig, SourceStatus};

use crate::AppState;
use crate::blobs::Held;
use crate::source_sync::{Hidden, SyncError};

/// What a tree entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    /// A symbolic link (mode 120000): its blob is the link target, not content.
    Symlink,
    /// A submodule: its id is a commit in another repository.
    Submodule,
}

/// One entry of a recursive tree listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    /// Its path from the repository root, `/`-separated.
    pub path: String,
    pub kind: EntryKind,
    /// The Git id of its blob, tree or (for a submodule) commit.
    pub sha: String,
    /// Its size in bytes for a file or symbolic link; 0 otherwise.
    pub size: u64,
    /// The identity the store gives the item across renames and moves (a SharePoint driveItem
    /// id); `None` where the path is the identity (GitHub, file shares, S3).
    pub remote_id: Option<String>,
}

/// Whether source content is copied into the content store during a sync or read on demand.
#[derive(Clone, Copy)]
pub(crate) enum ContentMode {
    Mirrored,
    #[allow(dead_code)]
    External,
}

/// What asking a source for its current contents found.
pub(crate) enum Look<S> {
    Unchanged { etag: Option<String> },
    Listing(Box<Listing<S>>),
}

/// A complete source listing and the source-specific state needed to fetch its content.
pub(crate) struct Listing<S> {
    pub entries: Vec<TreeEntry>,
    /// Tracked identities carried through because their share folder could not be read.
    pub protected: HashSet<NodeId>,
    pub bookmark: String,
    pub etag: Option<String>,
    pub credit: Option<String>,
    pub hidden: Hidden,
    #[allow(dead_code)]
    pub took: Duration,
    /// The modified time, in nanoseconds, of each file whose tag does not carry one, by the
    /// identity the store gives it (a SharePoint file's tag names its content only).
    pub modified: HashMap<String, i64>,
    /// The identities (as `TreeEntry::remote_id`) of items the store named that are left out of
    /// this listing for a cause known now (SharePoint permissions, a malware flag): they leave
    /// the library at once, not after the grace polls.
    pub gone: HashSet<String>,
    pub seen: S,
}

/// One snapshot of a source's per-library limits for a sync.
#[derive(Clone, Copy)]
pub(crate) struct SourceCaps {
    pub max_files: usize,
    pub max_bytes: Option<u64>,
}

impl SourceCaps {
    pub fn exceeded_by(self, files: usize, bytes: u64) -> bool {
        files > self.max_files || self.max_bytes.is_some_and(|maximum| bytes > maximum)
    }
}

/// A connected-library storage source.
pub(crate) trait StorageSource: Send + Sync {
    type Seen: Send + Sync;

    fn content(&self) -> ContentMode;

    fn look(
        &self,
        state: &AppState,
        config: &SourceConfig,
        status: &SourceStatus,
        dirty: bool,
    ) -> impl Future<Output = Result<Look<Self::Seen>, SyncError>> + Send;

    fn list(
        &self,
        state: &AppState,
        listing: &mut Listing<Self::Seen>,
    ) -> impl Future<Output = Result<(), SyncError>> + Send;

    fn caps(&self, state: &AppState) -> impl Future<Output = Result<SourceCaps, SyncError>> + Send;

    fn fetch(
        &self,
        state: &AppState,
        config: &SourceConfig,
        listing: &Listing<Self::Seen>,
        caps: SourceCaps,
        needed: &HashMap<String, u64>,
    ) -> impl Future<Output = Result<HashMap<String, Held>, SyncError>> + Send;
}
