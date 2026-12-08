//! Where rooms load documents from and write their checkpoints to, and when they write them.

use std::path::{Path, PathBuf};
use std::time::Duration;

use collab_core::ids::{DocId, Seq};
use revisions::{
    Author, BlobRef, Checkpoint, CheckpointError, ColumnRecord, GitError, ItemRecord, ItemVersion,
    LibraryRecord, ListChange, ListRecord, ListRepairSnapshot, Outcome, RevisionId, RevisionInfo,
    RevisionStore, SchemaChange, SchemaSnapshot, SiteRecord, SitesChange, Stored, TemplateRecord,
    TreeChange, TreeMove, TreeRecord, TypeRecord,
};
use serde_json::{Map, Value};
use tokio::time::Instant;
use uuid::Uuid;

/// The single library every document lives in until libraries can be chosen.
const LIBRARY: &str = "00000000-0000-0000-0000-000000000001";
/// How many times in all an empty room tries its final checkpoint before giving up.
const FINAL_ATTEMPTS: u32 = 10;
/// Longest wait between attempts at an empty room's final checkpoint.
const MAX_FINAL_DELAY: Duration = Duration::from_secs(30);

/// Stores and reads document revisions on behalf of rooms. Calls block, so rooms make them
/// from a blocking task.
pub trait Checkpointer: Send + Sync + 'static {
    /// Stores one checkpoint: a pointer to its content, which is already in the content store.
    ///
    /// # Errors
    /// Whatever the store reports, including `Stale` when `c.base` is not the current revision.
    fn write(&self, c: &Checkpoint<'_>) -> Result<Outcome, CheckpointError>;

    /// The document's current revision, or `None` if it has never been saved.
    ///
    /// # Errors
    /// Whatever the store reports when it cannot be read.
    fn load(&self, doc: DocId) -> Result<Option<Stored>, CheckpointError>;

    /// The content of `doc` as it was at `revision`; `None` if `revision` is not one of the
    /// document's.
    ///
    /// # Errors
    /// Whatever the store reports when it cannot be read.
    fn load_at(&self, doc: DocId, revision: &RevisionId)
    -> Result<Option<Stored>, CheckpointError>;

    /// Describes the revision `revision` of `doc`; `None` if it is not one.
    ///
    /// # Errors
    /// Whatever the store reports, including `Corrupt` for unreadable metadata.
    fn describe(
        &self,
        doc: DocId,
        revision: &RevisionId,
    ) -> Result<Option<RevisionInfo>, CheckpointError>;

    /// Every revision of `doc`, oldest first.
    ///
    /// # Errors
    /// Whatever the store reports, including `Corrupt` for unreadable metadata.
    fn history(&self, doc: DocId) -> Result<Vec<RevisionInfo>, CheckpointError>;

    /// Every document with a revision.
    ///
    /// # Errors
    /// Whatever the store reports when it cannot be read.
    fn documents(&self) -> Result<Vec<DocId>, GitError>;

    /// Told once by a file session of `doc` when it has ended. Must not block: work it starts
    /// runs elsewhere. By default nothing is done.
    fn session_ended(&self, _doc: DocId) {}

    /// Told by a file session of `doc` each time its room goes from occupied to empty, once per
    /// emptying (not again until someone has joined). The session may live on for its grace
    /// period. Must not block. By default nothing is done.
    fn room_emptied(&self, _doc: DocId) {}

    /// Records one change to the content tree as one commit credited to its author.
    ///
    /// # Errors
    /// Whatever the store reports; `Unsupported` unless the implementation keeps a tree.
    fn write_tree(&self, _change: &TreeChange<'_>) -> Result<RevisionId, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// Every record of the content tree.
    ///
    /// # Errors
    /// Whatever the store reports, including `Corrupt` for an unreadable record; `Unsupported`
    /// unless the implementation keeps a tree.
    fn read_tree(&self) -> Result<Vec<TreeRecord>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// The record of one node; `None` if there is none.
    ///
    /// # Errors
    /// Whatever the store reports, including `Corrupt` for an unreadable record; `Unsupported`
    /// unless the implementation keeps a tree.
    fn read_tree_record(&self, _id: Uuid) -> Result<Option<TreeRecord>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// Stores column and content-type definitions on the schema ref.
    ///
    /// # Errors
    /// Whatever the store reports, including `Stale` when the schema ref moved; `Unsupported`
    /// unless the implementation keeps schema records.
    fn write_schema(&self, _change: &SchemaChange<'_>) -> Result<RevisionId, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// Every current column and content-type definition.
    ///
    /// # Errors
    /// Whatever the store reports for unreadable records.
    fn read_schema(&self) -> Result<(Vec<ColumnRecord>, Vec<TypeRecord>), CheckpointError> {
        Ok((Vec::new(), Vec::new()))
    }

    /// Valid current definitions and individual corrupt files for start-up reconciliation.
    ///
    /// # Errors
    /// Whatever the store reports for an unreadable schema tree.
    fn read_schema_for_reconcile(&self) -> Result<SchemaSnapshot, CheckpointError> {
        let (columns, types) = self.read_schema()?;
        Ok(SchemaSnapshot {
            columns,
            types,
            failures: Vec::new(),
        })
    }

    /// The schema ref's current revision, or `None` when this checkpointer keeps no schema.
    ///
    /// # Errors
    /// Whatever the store reports when the ref cannot be read.
    fn schema_tip(&self) -> Result<Option<RevisionId>, CheckpointError> {
        Ok(None)
    }

    /// Stores one list change on that list's independent ref.
    ///
    /// # Errors
    /// Whatever the store reports; `Unsupported` unless the implementation keeps lists.
    fn write_list(&self, _change: &ListChange<'_>) -> Result<RevisionId, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// The current revision of `list`, if the implementation keeps it.
    ///
    /// # Errors
    /// Whatever the store reports when the ref cannot be read.
    fn list_tip(&self, _list: Uuid) -> Result<Option<RevisionId>, CheckpointError> {
        Ok(None)
    }

    /// The settings record of `list`, if one is stored.
    ///
    /// # Errors
    /// Whatever the store reports for an unreadable record.
    fn read_list_record(&self, _list: Uuid) -> Result<Option<ListRecord>, CheckpointError> {
        Ok(None)
    }

    /// The current item record, if one is stored.
    ///
    /// # Errors
    /// Whatever the store reports for an unreadable record.
    fn read_item(&self, _list: Uuid, _item: Uuid) -> Result<Option<ItemRecord>, CheckpointError> {
        Ok(None)
    }

    /// The item record at a particular list revision, if one is stored there.
    ///
    /// # Errors
    /// Whatever the store reports for an unreadable record.
    fn read_item_at(
        &self,
        _list: Uuid,
        _item: Uuid,
        _at: &RevisionId,
    ) -> Result<Option<ItemRecord>, CheckpointError> {
        Ok(None)
    }

    /// Every current item in `list`.
    ///
    /// # Errors
    /// Whatever the store reports for unreadable records.
    fn read_items(&self, _list: Uuid) -> Result<Vec<ItemRecord>, CheckpointError> {
        Ok(Vec::new())
    }

    /// Every current item in `list`, paired with its accepted mirrored revision.
    ///
    /// # Errors
    /// Whatever the store reports for unreadable records or history.
    fn read_items_with_versions(
        &self,
        _list: Uuid,
    ) -> Result<Vec<(ItemRecord, RevisionId)>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// The authoritative full or incremental item snapshot needed to repair a list mirror.
    ///
    /// # Errors
    /// Whatever the store reports for unreadable records or history; `Unsupported` unless the
    /// implementation supports list repair.
    fn read_items_for_repair(
        &self,
        _list: Uuid,
        _synced_tip: Option<&RevisionId>,
        _force_full: bool,
    ) -> Result<ListRepairSnapshot, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// Bytes of every accepted ordinary item save in `list`.
    ///
    /// # Errors
    /// Whatever the store reports for unreadable list history; `Unsupported` unless the
    /// implementation supports list usage rebuilds.
    fn list_usage_bytes(&self, _list: Uuid) -> Result<u64, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// Revisions that changed one item, newest first.
    ///
    /// # Errors
    /// Whatever the store reports when history cannot be read.
    fn item_history(
        &self,
        _list: Uuid,
        _item: Uuid,
        _before: Option<&RevisionId>,
        _limit: usize,
    ) -> Result<Vec<ItemVersion>, CheckpointError> {
        Ok(Vec::new())
    }

    /// Moves the tree records still at their places from before the sub-folders into them, in
    /// one commit credited to `author`; nothing when there are none.
    ///
    /// # Errors
    /// Whatever the store reports; `Unsupported` unless the implementation keeps a tree.
    fn move_tree_records(&self, _author: &Author) -> Result<TreeMove, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// Stores the first versions of several new documents as one commit credited to `author`
    /// (see [`RevisionStore::checkpoint_new`]); answers that commit.
    ///
    /// # Errors
    /// Whatever the store reports, including `Stale` when a document has a revision already;
    /// `Unsupported` unless the implementation keeps several documents in one commit.
    fn write_new(
        &self,
        _author: &Author,
        _message: &str,
        _checkpoints: &[Checkpoint<'_>],
    ) -> Result<RevisionId, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// Records one change to the site records, library records, saved templates or global
    /// navigation, with the tree records that go with it, as one commit (see [`RevisionStore::write_sites`]).
    ///
    /// A store that keeps no site records writes the tree records alone, as
    /// [`Checkpointer::write_tree`] does (its sites then read as having no record, with the
    /// organisation's defaults); with no tree records it answers `Unsupported`.
    ///
    /// # Errors
    /// Whatever the store reports.
    fn write_sites(&self, change: &SitesChange<'_>) -> Result<RevisionId, CheckpointError> {
        if change.tree.is_empty() {
            return Err(CheckpointError::Unsupported);
        }
        self.write_tree(&TreeChange {
            author: change.author,
            message: change.message,
            records: change.tree,
        })
    }

    /// Every site record.
    ///
    /// # Errors
    /// Whatever the store reports, including `Corrupt` for an unreadable record; `Unsupported`
    /// unless the implementation keeps site records.
    fn read_sites(&self) -> Result<Vec<SiteRecord>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// The record of one site; `None` if it has none.
    ///
    /// # Errors
    /// Whatever the store reports, including `Corrupt` for an unreadable record; `Unsupported`
    /// unless the implementation keeps site records.
    fn read_site_record(&self, _id: Uuid) -> Result<Option<SiteRecord>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// Every library record.
    ///
    /// # Errors
    /// Whatever the store reports, including `Corrupt` for an unreadable record; `Unsupported`
    /// unless the implementation keeps library records.
    fn read_libraries(&self) -> Result<Vec<LibraryRecord>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// The record of one library; `None` if it has none.
    ///
    /// # Errors
    /// Whatever the store reports, including `Corrupt` for an unreadable record; `Unsupported`
    /// unless the implementation keeps library records.
    fn read_library_record(&self, _id: Uuid) -> Result<Option<LibraryRecord>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// Every saved template, deleted ones included.
    ///
    /// # Errors
    /// Whatever the store reports; `Unsupported` unless the implementation keeps templates.
    fn read_templates(&self) -> Result<Vec<TemplateRecord>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// The organisation's global navigation; `None` if none was ever recorded.
    ///
    /// # Errors
    /// Whatever the store reports; `Unsupported` unless the implementation keeps it.
    fn read_org_navigation(&self) -> Result<Option<revisions::OrgNavigation>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }

    /// The organisation's brand centre; `None` if none was ever recorded.
    ///
    /// # Errors
    /// Whatever the store reports; `Unsupported` unless the implementation keeps it.
    fn read_org_brand(&self) -> Result<Option<revisions::brand::OrgBrand>, CheckpointError> {
        Err(CheckpointError::Unsupported)
    }
}

impl Checkpointer for RevisionStore {
    fn write(&self, c: &Checkpoint<'_>) -> Result<Outcome, CheckpointError> {
        self.checkpoint(c)
    }

    fn load(&self, doc: DocId) -> Result<Option<Stored>, CheckpointError> {
        self.read(doc, None)
    }

    fn load_at(
        &self,
        doc: DocId,
        revision: &RevisionId,
    ) -> Result<Option<Stored>, CheckpointError> {
        self.read(doc, Some(revision))
    }

    fn describe(
        &self,
        doc: DocId,
        revision: &RevisionId,
    ) -> Result<Option<RevisionInfo>, CheckpointError> {
        RevisionStore::describe(self, doc, revision)
    }

    fn history(&self, doc: DocId) -> Result<Vec<RevisionInfo>, CheckpointError> {
        RevisionStore::history(self, doc)
    }

    fn documents(&self) -> Result<Vec<DocId>, GitError> {
        RevisionStore::documents(self)
    }

    fn write_tree(&self, change: &TreeChange<'_>) -> Result<RevisionId, CheckpointError> {
        RevisionStore::write_tree(self, change)
    }

    fn read_tree(&self) -> Result<Vec<TreeRecord>, CheckpointError> {
        RevisionStore::read_tree(self)
    }

    fn read_tree_record(&self, id: Uuid) -> Result<Option<TreeRecord>, CheckpointError> {
        RevisionStore::read_tree_record(self, id)
    }

    fn write_schema(&self, change: &SchemaChange<'_>) -> Result<RevisionId, CheckpointError> {
        RevisionStore::write_schema(self, change)
    }

    fn read_schema(&self) -> Result<(Vec<ColumnRecord>, Vec<TypeRecord>), CheckpointError> {
        RevisionStore::read_schema(self)
    }

    fn read_schema_for_reconcile(&self) -> Result<SchemaSnapshot, CheckpointError> {
        RevisionStore::read_schema_for_reconcile(self)
    }

    fn schema_tip(&self) -> Result<Option<RevisionId>, CheckpointError> {
        RevisionStore::schema_tip(self)
    }

    fn write_list(&self, change: &ListChange<'_>) -> Result<RevisionId, CheckpointError> {
        RevisionStore::write_list(self, change)
    }

    fn list_tip(&self, list: Uuid) -> Result<Option<RevisionId>, CheckpointError> {
        RevisionStore::list_tip(self, list)
    }

    fn read_list_record(&self, list: Uuid) -> Result<Option<ListRecord>, CheckpointError> {
        RevisionStore::read_list_record(self, list)
    }

    fn read_item(&self, list: Uuid, item: Uuid) -> Result<Option<ItemRecord>, CheckpointError> {
        RevisionStore::read_item(self, list, item)
    }

    fn read_item_at(
        &self,
        list: Uuid,
        item: Uuid,
        at: &RevisionId,
    ) -> Result<Option<ItemRecord>, CheckpointError> {
        RevisionStore::read_item_at(self, list, item, at)
    }

    fn read_items(&self, list: Uuid) -> Result<Vec<ItemRecord>, CheckpointError> {
        RevisionStore::read_items(self, list)
    }

    fn read_items_with_versions(
        &self,
        list: Uuid,
    ) -> Result<Vec<(ItemRecord, RevisionId)>, CheckpointError> {
        RevisionStore::read_items_with_versions(self, list)
    }

    fn read_items_for_repair(
        &self,
        list: Uuid,
        synced_tip: Option<&RevisionId>,
        force_full: bool,
    ) -> Result<ListRepairSnapshot, CheckpointError> {
        RevisionStore::read_items_for_repair(self, list, synced_tip, force_full)
    }

    fn list_usage_bytes(&self, list: Uuid) -> Result<u64, CheckpointError> {
        RevisionStore::list_usage_bytes(self, list)
    }

    fn item_history(
        &self,
        list: Uuid,
        item: Uuid,
        before: Option<&RevisionId>,
        limit: usize,
    ) -> Result<Vec<ItemVersion>, CheckpointError> {
        RevisionStore::item_history(self, list, item, before, limit)
    }

    fn move_tree_records(&self, author: &Author) -> Result<TreeMove, CheckpointError> {
        RevisionStore::move_tree_records(self, author)
    }

    fn write_new(
        &self,
        author: &Author,
        message: &str,
        checkpoints: &[Checkpoint<'_>],
    ) -> Result<RevisionId, CheckpointError> {
        self.checkpoint_new(author, message, checkpoints)
    }

    fn write_sites(&self, change: &SitesChange<'_>) -> Result<RevisionId, CheckpointError> {
        RevisionStore::write_sites(self, change)
    }

    fn read_sites(&self) -> Result<Vec<SiteRecord>, CheckpointError> {
        RevisionStore::read_sites(self)
    }

    fn read_site_record(&self, id: Uuid) -> Result<Option<SiteRecord>, CheckpointError> {
        RevisionStore::read_site_record(self, id)
    }

    fn read_libraries(&self) -> Result<Vec<LibraryRecord>, CheckpointError> {
        RevisionStore::read_libraries(self)
    }

    fn read_library_record(&self, id: Uuid) -> Result<Option<LibraryRecord>, CheckpointError> {
        RevisionStore::read_library_record(self, id)
    }

    fn read_templates(&self) -> Result<Vec<TemplateRecord>, CheckpointError> {
        RevisionStore::read_templates(self)
    }

    fn read_org_navigation(&self) -> Result<Option<revisions::OrgNavigation>, CheckpointError> {
        RevisionStore::read_org_navigation(self)
    }

    fn read_org_brand(&self) -> Result<Option<revisions::brand::OrgBrand>, CheckpointError> {
        RevisionStore::read_org_brand(self)
    }
}

/// The library repository under `data_dir`.
#[must_use]
pub fn library_path(data_dir: &Path) -> PathBuf {
    data_dir.join("libraries").join(format!("{LIBRARY}.git"))
}

/// When checkpoints are written.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    /// Written once no change has arrived for this long.
    pub idle: Duration,
    /// Written at the latest this long after the first unsaved change.
    pub max: Duration,
}

/// One checkpoint to write, taken from the room when it starts.
pub(crate) struct SaveJob {
    text: String,
    base: Option<RevisionId>,
    authors: Vec<Author>,
    /// The document fields, carried forward unchanged from the revision the room loaded.
    fields: Map<String, Value>,
}

impl SaveJob {
    /// The revision this checkpoint is based on.
    pub(crate) fn base(&self) -> Option<&RevisionId> {
        self.base.as_ref()
    }

    /// The ids of the people credited with this checkpoint, in first-seen order.
    pub(crate) fn author_ids(&self) -> Vec<String> {
        self.authors.iter().map(|a| a.id.clone()).collect()
    }

    /// The text to store.
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Writes the checkpoint of `doc`, stored under the document's name `file_name`, its
    /// content `blob`: the text, already in the content store. Blocks.
    pub(crate) fn write(
        &self,
        doc: DocId,
        file_name: &str,
        blob: BlobRef,
        store: &dyn Checkpointer,
    ) -> Result<Outcome, CheckpointError> {
        store.write(&Checkpoint {
            doc,
            file_name,
            blob,
            base: self.base.as_ref(),
            authors: &self.authors,
            fields: &self.fields,
        })
    }
}

/// Why a checkpoint stored nothing.
#[derive(Debug)]
pub(crate) enum WriteError {
    /// The document has a revision the checkpoint was not based on: someone else saved it.
    Stale {
        /// The document's current revision, if it has one.
        current: Option<RevisionId>,
    },
    /// Anything else; worth trying again.
    Failed(String),
}

impl From<CheckpointError> for WriteError {
    fn from(e: CheckpointError) -> Self {
        match e {
            CheckpointError::Stale { current } => WriteError::Stale { current },
            other => WriteError::Failed(other.to_string()),
        }
    }
}

/// How a checkpoint ended.
#[derive(Debug)]
pub(crate) enum Finished {
    /// Everything through `through` is stored as `revision`.
    Saved { revision: RevisionId, through: Seq },
    /// Nothing was stored; it is retried after the idle time, or in an empty room after a wait
    /// that doubles with each failure (see [`final_delay`]).
    Failed {
        through: Seq,
        error: String,
        /// The room is empty and has used up its final attempts.
        gave_up: bool,
    },
    /// Nothing was stored because the document was saved from elsewhere. No checkpoint is
    /// tried again: the room is in conflict for the rest of its life.
    Conflict {
        through: Seq,
        /// The document's current revision, if it has one.
        current: Option<RevisionId>,
    },
}

struct Contributor {
    author: Author,
    /// The last log position this author changed.
    last: Seq,
}

/// Decides when a room writes a checkpoint and keeps what the next one needs: the revision it
/// is based on and who has contributed since the last one.
pub(crate) struct Schedule {
    timing: Timing,
    /// The revision last loaded or written.
    revision: Option<RevisionId>,
    /// The log position the stored revision corresponds to.
    saved_through: Seq,
    /// In first-seen order.
    contributors: Vec<Contributor>,
    first_unsaved: Option<Instant>,
    last_change: Option<Instant>,
    /// The log position the running checkpoint covers.
    running: Option<Seq>,
    /// The first change that arrived while the running checkpoint was being written.
    first_during_run: Option<Instant>,
    /// No checkpoint starts before this, after a failure.
    retry_at: Option<Instant>,
    /// Failed attempts since the room became empty.
    final_failures: u32,
    gave_up: bool,
    /// A checkpoint was refused as stale; nothing is saved any more.
    conflict: bool,
    /// The document fields every checkpoint stores: those of the revision the room loaded.
    fields: Map<String, Value>,
}

impl Schedule {
    /// A schedule for a room whose log starts at `head`, holding `revision`.
    pub(crate) fn new(revision: Option<RevisionId>, head: Seq, timing: Timing) -> Self {
        Self {
            timing,
            revision,
            saved_through: head,
            contributors: Vec::new(),
            first_unsaved: None,
            last_change: None,
            running: None,
            first_during_run: None,
            retry_at: None,
            final_failures: 0,
            gave_up: false,
            conflict: false,
            fields: Map::new(),
        }
    }

    /// The same schedule, storing `fields` with every checkpoint instead of none.
    pub(crate) fn with_fields(mut self, fields: Map<String, Value>) -> Self {
        self.fields = fields;
        self
    }

    /// Whether a checkpoint was refused because the document was saved from elsewhere.
    pub(crate) fn in_conflict(&self) -> bool {
        self.conflict
    }

    /// The revision last loaded or written.
    pub(crate) fn revision(&self) -> Option<&RevisionId> {
        self.revision.as_ref()
    }

    /// The log position the stored revision covers.
    pub(crate) fn saved_through(&self) -> Seq {
        self.saved_through
    }

    fn unsaved(&self, head: Seq) -> bool {
        head > self.saved_through
    }

    /// Records a committed change at `seq` by `author`.
    pub(crate) fn changed(&mut self, author: Author, seq: Seq) {
        let now = Instant::now();
        self.last_change = Some(now);
        self.first_unsaved.get_or_insert(now);
        if self.running.is_some() {
            self.first_during_run.get_or_insert(now);
        }
        match self
            .contributors
            .iter_mut()
            .find(|c| c.author.id == author.id)
        {
            Some(c) => {
                c.author.name = author.name;
                c.last = seq;
            }
            None => self.contributors.push(Contributor { author, last: seq }),
        }
    }

    /// Someone joined: an empty room that was giving up on saving tries again.
    pub(crate) fn joined(&mut self) {
        self.final_failures = 0;
        self.gave_up = false;
    }

    /// When the next checkpoint should start, if one is needed and none is running. An empty
    /// room saves straight away.
    pub(crate) fn due(&self, head: Seq, empty: bool) -> Option<Instant> {
        if self.running.is_some() || self.gave_up || self.conflict || !self.unsaved(head) {
            return None;
        }
        let now = Instant::now();
        let due = if empty {
            now
        } else {
            let last = self.last_change.unwrap_or(now);
            let first = self.first_unsaved.unwrap_or(now);
            let idle = last.checked_add(self.timing.idle).unwrap_or(last);
            let max = first.checked_add(self.timing.max).unwrap_or(first);
            idle.min(max)
        };
        Some(self.retry_at.map_or(due, |retry| due.max(retry)))
    }

    /// Starts a checkpoint of `text`, the document at `head`, unless one is running, nothing
    /// is unsaved or the room is in conflict.
    pub(crate) fn start(&mut self, head: Seq, text: String) -> Option<SaveJob> {
        if self.running.is_some() || self.conflict || !self.unsaved(head) {
            return None;
        }
        self.running = Some(head);
        self.first_during_run = None;
        Some(SaveJob {
            text,
            base: self.revision.clone(),
            authors: self.contributors.iter().map(|c| c.author.clone()).collect(),
            fields: self.fields.clone(),
        })
    }

    /// Records how the running checkpoint ended; `head` and `empty` describe the room now.
    /// `None` if no checkpoint was running.
    pub(crate) fn finish(
        &mut self,
        result: Result<Outcome, WriteError>,
        head: Seq,
        empty: bool,
    ) -> Option<Finished> {
        let through = self.running.take()?;
        let first_during_run = self.first_during_run.take();
        match result {
            Ok(Outcome::Written(revision) | Outcome::Unchanged(revision)) => {
                self.revision = Some(revision.clone());
                self.saved_through = through;
                self.contributors.retain(|c| c.last > through);
                self.first_unsaved = if self.unsaved(head) {
                    first_during_run.or_else(|| Some(Instant::now()))
                } else {
                    None
                };
                self.retry_at = None;
                self.final_failures = 0;
                Some(Finished::Saved { revision, through })
            }
            Err(WriteError::Stale { current }) => {
                self.conflict = true;
                Some(Finished::Conflict { through, current })
            }
            Err(WriteError::Failed(error)) => {
                let delay = if empty {
                    self.final_failures = self.final_failures.saturating_add(1);
                    self.gave_up = self.final_failures >= FINAL_ATTEMPTS;
                    final_delay(self.timing.idle, self.final_failures)
                } else {
                    self.timing.idle
                };
                let now = Instant::now();
                self.retry_at = Some(now.checked_add(delay).unwrap_or(now));
                Some(Finished::Failed {
                    through,
                    error,
                    gave_up: self.gave_up,
                })
            }
        }
    }

    /// Whether an empty room may end: nothing is running and everything is saved, or it gave
    /// up trying, or it is in conflict.
    pub(crate) fn may_end(&self, head: Seq) -> bool {
        self.running.is_none() && (self.gave_up || self.conflict || !self.unsaved(head))
    }
}

/// The wait after an empty room's `failures`-th failed final checkpoint: `idle`, doubled for
/// each earlier failure, at most [`MAX_FINAL_DELAY`].
fn final_delay(idle: Duration, failures: u32) -> Duration {
    let factor = 1u32
        .checked_shl(failures.saturating_sub(1))
        .unwrap_or(u32::MAX);
    idle.checked_mul(factor)
        .unwrap_or(MAX_FINAL_DELAY)
        .min(MAX_FINAL_DELAY)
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

    fn timing() -> Timing {
        Timing {
            idle: Duration::from_millis(100),
            max: Duration::from_secs(30),
        }
    }

    fn author(id: &str) -> Author {
        Author {
            id: id.into(),
            name: id.into(),
        }
    }

    fn rev(n: u8) -> RevisionId {
        format!("{n:040x}").parse().unwrap()
    }

    #[test]
    fn nothing_is_due_until_something_changes() {
        let s = Schedule::new(None, Seq(0), timing());
        assert!(s.due(Seq(0), false).is_none());
        assert!(s.due(Seq(0), true).is_none());
        assert!(s.may_end(Seq(0)));
    }

    #[test]
    fn contributors_after_the_saved_point_are_kept() {
        let mut s = Schedule::new(None, Seq(0), timing());
        s.changed(author("a"), Seq(1));
        let job = s.start(Seq(1), "x".into()).unwrap();
        assert_eq!(job.authors, vec![author("a")]);
        assert!(s.start(Seq(1), "x".into()).is_none(), "one at a time");
        s.changed(author("b"), Seq(2));
        let done = s.finish(Ok(Outcome::Written(rev(1))), Seq(2), false);
        assert!(matches!(
            done,
            Some(Finished::Saved {
                through: Seq(1),
                ..
            })
        ));
        assert_eq!(s.revision(), Some(&rev(1)));
        assert_eq!(s.saved_through(), Seq(1));
        assert!(s.due(Seq(2), false).is_some());
        let job = s.start(Seq(2), "xy".into()).unwrap();
        assert_eq!(job.authors, vec![author("b")]);
        assert_eq!(job.base, Some(rev(1)));
    }

    #[test]
    fn one_author_is_credited_once_under_their_latest_name() {
        let mut s = Schedule::new(None, Seq(0), timing());
        s.changed(author("a"), Seq(1));
        s.changed(author("b"), Seq(2));
        s.changed(
            Author {
                id: "a".into(),
                name: "A2".into(),
            },
            Seq(3),
        );
        let job = s.start(Seq(3), "x".into()).unwrap();
        assert_eq!(
            job.authors,
            vec![
                Author {
                    id: "a".into(),
                    name: "A2".into()
                },
                author("b")
            ]
        );
    }

    #[test]
    fn empty_room_gives_up_after_its_final_attempts() {
        let mut s = Schedule::new(None, Seq(0), timing());
        s.changed(author("a"), Seq(1));
        for attempt in 1..=FINAL_ATTEMPTS {
            assert!(!s.may_end(Seq(1)));
            s.start(Seq(1), "x".into()).unwrap();
            let before = Instant::now();
            let done = s
                .finish(Err(WriteError::Failed("no".into())), Seq(1), true)
                .unwrap();
            let Finished::Failed { gave_up, .. } = done else {
                panic!("expected failure");
            };
            assert_eq!(gave_up, attempt == FINAL_ATTEMPTS);
            if !gave_up {
                // The next attempt waits for the delay, which doubles with each failure.
                let due = s.due(Seq(1), true).unwrap();
                assert!(due >= before + final_delay(timing().idle, attempt));
            }
        }
        assert!(s.may_end(Seq(1)));
        assert!(s.due(Seq(1), true).is_none());
        s.joined();
        assert!(!s.may_end(Seq(1)));
        assert!(s.due(Seq(1), false).is_some());
    }

    #[test]
    fn final_delay_doubles_from_idle_up_to_thirty_seconds() {
        let idle = Duration::from_secs(2);
        let delays: Vec<u64> = (1..=FINAL_ATTEMPTS)
            .map(|n| final_delay(idle, n).as_secs())
            .collect();
        assert_eq!(delays, vec![2, 4, 8, 16, 30, 30, 30, 30, 30, 30]);
        let quick = Duration::from_millis(100);
        assert_eq!(final_delay(quick, 1), quick);
        assert_eq!(final_delay(quick, 3), Duration::from_millis(400));
        assert_eq!(final_delay(quick, 40), MAX_FINAL_DELAY);
    }

    #[test]
    fn every_checkpoint_keeps_the_loaded_fields() {
        let mut fields = Map::new();
        fields.insert("status".into(), Value::String("draft".into()));
        let mut s = Schedule::new(Some(rev(1)), Seq(0), timing()).with_fields(fields.clone());
        s.changed(author("a"), Seq(1));
        assert_eq!(s.start(Seq(1), "x".into()).unwrap().fields, fields);
        s.finish(Ok(Outcome::Written(rev(2))), Seq(2), false);
        s.changed(author("a"), Seq(2));
        assert_eq!(s.start(Seq(2), "xy".into()).unwrap().fields, fields);
    }

    #[test]
    fn stale_checkpoint_stops_saving_for_good() {
        let mut s = Schedule::new(Some(rev(1)), Seq(0), timing());
        s.changed(author("a"), Seq(1));
        s.start(Seq(1), "x".into()).unwrap();
        let done = s.finish(Err(WriteError::Stale { current: None }), Seq(1), false);
        assert!(matches!(
            done,
            Some(Finished::Conflict {
                through: Seq(1),
                ..
            })
        ));
        assert!(s.in_conflict());
        assert_eq!(s.revision(), Some(&rev(1)), "nothing was saved");
        s.changed(author("a"), Seq(2));
        s.joined();
        assert!(s.in_conflict(), "joining does not end a conflict");
        assert!(s.due(Seq(2), false).is_none());
        assert!(s.due(Seq(2), true).is_none());
        assert!(s.start(Seq(2), "xy".into()).is_none());
        assert!(s.may_end(Seq(2)), "unsaved changes do not keep it open");
    }

    #[test]
    fn failure_delays_the_next_attempt() {
        let mut s = Schedule::new(None, Seq(0), timing());
        s.changed(author("a"), Seq(1));
        s.start(Seq(1), "x".into()).unwrap();
        let before = Instant::now();
        s.finish(Err(WriteError::Failed("no".into())), Seq(1), true);
        let due = s.due(Seq(1), true).unwrap();
        assert!(due >= before + timing().idle);
    }

    /// Typing that never pauses keeps pushing the idle deadline back, but the checkpoint is
    /// still due `max` after the first unsaved change.
    #[tokio::test(start_paused = true)]
    async fn checkpoint_is_due_at_max_while_typing_continues() {
        let t = Timing {
            idle: Duration::from_millis(100),
            max: Duration::from_secs(1),
        };
        let mut s = Schedule::new(None, Seq(0), t);
        let first = Instant::now();
        s.changed(author("a"), Seq(1));
        let mut seq = 1;
        // A change every 50 ms, never leaving the 100 ms idle gap.
        while Instant::now() < first + Duration::from_millis(950) {
            tokio::time::advance(Duration::from_millis(50)).await;
            seq += 1;
            s.changed(author("a"), Seq(seq));
            let due = s.due(Seq(seq), false).unwrap();
            assert!(due <= first + t.max, "due after max");
            // While the idle gap ends before `max` it is the one in force.
            assert_eq!(due, (Instant::now() + t.idle).min(first + t.max));
        }
        // The idle deadline is now past `max`: the checkpoint is due exactly at max.
        assert!(Instant::now() + t.idle > first + t.max);
        assert_eq!(s.due(Seq(seq), false), Some(first + t.max));
        tokio::time::advance(first + t.max - Instant::now()).await;
        assert!(s.due(Seq(seq), false).unwrap() <= Instant::now());
    }
}
