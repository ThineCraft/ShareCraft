//! Changes to the content tree (create, rename, move, copy, delete, and the recycle bin's
//! restore and purge), the start-up reconcile of PostgreSQL's mirror with Git, and adopting
//! documents recorded before the tree.
//!
//! Every change is judged under the server's tree lock, recorded as one Git commit credited to
//! the person who made it, then mirrored into PostgreSQL in one transaction that locks the
//! rows concerned and judges the person's access again. Git is the authority: each record is
//! built from the node's current record in Git, never from PostgreSQL.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use collab_core::ids::{DocId, NodeId, UserId};
use protocol::RemovedReason;
use records::{
    Access, AccessError, BinStage, ClaimId, Db, DbError, Document, Editor, ExternalEntry,
    LibraryKind, LibrarySettings, NewEvent, Node, NodeChange, NodeKind, NodeRow, NodesApplied,
    OrgPolicy, Perms, QuotaError, Reservation, SiteKind, SiteSettings, SourceItem, User,
    is_format_char, validate_description, validate_document_name, validate_language,
    validate_node_name, validate_template_body, validate_time_zone,
};
use records::{Origin, check_name, check_size};
use revisions::brand::{FontPackage, Look, OrgBrand, TemplateLook};
use revisions::{
    Author, BlobRef, Checkpoint, CheckpointError, Content, GitError, LibraryFields, LibraryRecord,
    ListChange, ListRecord, OrgNavigation, SITE_SCHEMA, SiteRecord, SitesChange, Stamp,
    TemplateBody, TemplateFolder, TemplateLibrary, TemplateNavItem, TemplateRecord, TreeChange,
    TreeMove, TreeRecord,
};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::blobs::{Held, commit as commit_reservation, release};
use crate::brand::BrandError;
use crate::checkpoint::Checkpointer;
use crate::projection::record_first;
use crate::room::{AccessChange, credited_name};

/// The format version of the tree records this server writes.
const TREE_SCHEMA: u32 = 1;
/// The name of the library the built-in templates give a new site.
pub(crate) const LIBRARY_NAME: &str = "Documents";
/// The name of the site existing documents are adopted into.
const HOME_SITE: &str = "Home";
/// The author id of changes the server makes on its own.
const SERVER_AUTHOR_ID: &str = "sharecraft";
/// The author name of changes the server makes on its own.
const SERVER_AUTHOR_NAME: &str = "ShareCraft";
/// Longest node name, in characters.
const MAX_NAME_CHARS: usize = 120;
/// Characters a node name may not hold.
const REFUSED_CHARS: [char; 9] = ['"', '*', ':', '<', '>', '?', '/', '\\', '|'];

/// One change to the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeOp {
    /// Creates a site (no parent), a library (in a site) or a folder (in a library or
    /// folder) with the identifier `id`. Files are created with [`create_document`].
    Create {
        parent: Option<NodeId>,
        kind: NodeKind,
        name: String,
        id: NodeId,
    },
    /// Renames a node.
    Rename { id: NodeId, name: String },
    /// Moves a folder or file into the library or folder `parent`.
    Move { id: NodeId, parent: NodeId },
    /// Deletes a file or list, or a folder or library with every live item below it, to the
    /// first stage of the site's recycle bin: one entry, `id`, for all of them.
    Delete { id: NodeId },
    /// Restores the recycle bin entry `id`, with everything deleted with it, where it was (see
    /// [`apply`]).
    Restore { id: NodeId },
    /// Moves the recycle bin entry `id` from the first stage to the second.
    ToSecondStage { id: NodeId },
    /// Purges the recycle bin entry `id`, in the second stage, with everything deleted with it.
    Purge { id: NodeId },
    /// Copies the file or folder `id` (a folder with every live item below it the person may
    /// view) into the library or folder `parent`, named `name` or as it is (see [`apply`]).
    Copy {
        id: NodeId,
        parent: NodeId,
        name: Option<String>,
    },
    /// Copies the template file `template` into the library `library`, or into its folder
    /// `parent`, named `name` (given the template's extension when it lacks it) or as the
    /// template is: "New from template" (see [`apply`]).
    FromTemplate {
        library: NodeId,
        template: NodeId,
        parent: Option<NodeId>,
        name: Option<String>,
    },
}

/// What [`apply`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    /// The node the change is about, as PostgreSQL then holds it: for a copy, the new one.
    pub node: Node,
    /// Every file the change deleted: their open sessions end.
    pub deleted: Vec<DocId>,
    /// A restored item whose name was taken meanwhile, and the name it had; or a copy whose
    /// name had to change, and the name asked for.
    pub renamed: Option<(NodeId, String)>,
}

/// Why reading or repairing the tree, or adopting documents, failed.
#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    /// Git could not be read or written.
    #[error("Git: {0}")]
    Git(#[from] CheckpointError),
    /// The database failed.
    #[error("database: {0}")]
    Db(#[from] DbError),
    /// Documents wait to be adopted, and nobody could own them.
    #[error(
        "existing documents need an administrator to own them, and there is no enabled \
         administrator; add one with `sharecraft-server add-user --admin --email <email> \
         --name <name>` and start the server again"
    )]
    NoAdministrator,
}

/// What a reconcile of the tree did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeReport {
    /// Nodes found in Git.
    pub nodes: usize,
    /// Rows written because they differed from Git.
    pub updated: usize,
    /// Nodes that could not be written, and why.
    pub failed: Vec<(Uuid, String)>,
}

impl fmt::Display for TreeReport {
    /// One line with the counts.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} nodes in Git, {} updated, {} failed",
            self.nodes,
            self.updated,
            self.failed.len()
        )
    }
}

/// What adopting existing documents did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Adopted {
    /// The Home site the documents are in; `None` if there is none (the run only moved grants
    /// or gave groups to sites that had none).
    pub site: Option<NodeId>,
    /// The Home site's Documents library; `None` as for `site`.
    pub library: Option<NodeId>,
    /// Documents placed in the tree by this run.
    pub documents: usize,
    /// Of those, the documents whose name had to change.
    pub renamed: usize,
    /// Documents that became scopes because they had grants of their own.
    pub scopes: u64,
    /// Grants moved onto the tree.
    pub grants: u64,
}

impl fmt::Display for Adopted {
    /// One line with the counts.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} documents adopted into {HOME_SITE}, {} renamed, {} grants moved",
            self.documents, self.renamed, self.grants
        )
    }
}

/// The take-back of a refused change that could not be written to Git. It is written before
/// the next reconcile, which would otherwise copy the refused change from Git into PostgreSQL.
pub(crate) struct PendingUndo {
    author: Author,
    message: String,
    undo: Undo,
}

/// What takes a change back, written as one commit: tree records, site records, sites whose
/// record is removed (their creation taken back), saved templates put back, templates whose
/// record is removed (their saving taken back), the global navigation put back, the brand
/// centre put back, library records put back and libraries whose record is removed (a
/// creation, or the first change of a library with no record, taken back).
#[derive(Clone, Debug, Default)]
pub(crate) struct Undo {
    pub(crate) records: Vec<TreeRecord>,
    pub(crate) sites: Vec<SiteRecord>,
    pub(crate) removed_sites: Vec<Uuid>,
    pub(crate) templates: Vec<TemplateRecord>,
    pub(crate) removed_templates: Vec<Uuid>,
    /// The global navigation put back.
    pub(crate) org_navigation: Option<OrgNavigation>,
    /// The brand centre put back.
    pub(crate) org_brand: Option<OrgBrand>,
    pub(crate) libraries: Vec<LibraryRecord>,
    pub(crate) removed_libraries: Vec<Uuid>,
}

impl Undo {
    /// Whether it writes tree records alone.
    fn tree_only(&self) -> bool {
        self.sites.is_empty()
            && self.removed_sites.is_empty()
            && self.templates.is_empty()
            && self.removed_templates.is_empty()
            && self.org_navigation.is_none()
            && self.org_brand.is_none()
            && self.libraries.is_empty()
            && self.removed_libraries.is_empty()
    }
}

/// A new site's shape and settings: what a template makes, with the fields given at creation
/// in place of the template's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteShape {
    /// The template it comes from: a saved template's id or a built-in name.
    pub template: String,
    pub kind: SiteKind,
    /// What the site is for; 0 to 500 characters.
    pub description: String,
    /// A BCP 47 language tag.
    pub language: String,
    /// An IANA time zone name.
    pub time_zone: String,
    /// Its libraries, each with its folders.
    pub libraries: Vec<TemplateLibrary>,
    /// Its navigation, libraries named and audiences by purpose; `None` for automatic.
    pub navigation: Option<Vec<TemplateNavItem>>,
    /// Its look, images and fonts as references to the brand centre; `None` for the default.
    pub look: Option<TemplateLook>,
}

impl SiteShape {
    /// The shape the template `template` (an id or a built-in name) with `body` makes.
    #[must_use]
    pub fn from_body(template: &str, body: TemplateBody) -> Option<SiteShape> {
        Some(SiteShape {
            template: template.to_owned(),
            kind: SiteKind::parse(&body.kind)?,
            description: String::new(),
            language: body.language,
            time_zone: body.time_zone,
            libraries: body.libraries,
            navigation: body.navigation,
            look: body.look,
        })
    }

    /// The body of a template that makes this shape.
    fn body(&self) -> TemplateBody {
        TemplateBody {
            kind: self.kind.as_str().to_owned(),
            language: self.language.clone(),
            time_zone: self.time_zone.clone(),
            libraries: self.libraries.clone(),
            navigation: self.navigation.clone(),
            look: self.look.clone(),
        }
    }
}

/// The look a new site is made with, worked out from its shape's (see
/// [`crate::looks::template_site_look`]): the look with its images and fonts as snapshots, the
/// site's own font package it brings, and the references that were left out.
#[derive(Clone, Debug, Default)]
pub struct NewSiteLook {
    /// The look; `None` for the default.
    pub look: Option<Look>,
    /// The site's own font packages.
    pub font_packages: Vec<FontPackage>,
    /// The references of the shape's look that were left out.
    pub unresolved: Vec<crate::templates::Unresolved>,
}

/// A change worked out and judged, ready to be committed and mirrored.
struct Plan {
    /// The node the change is about.
    id: NodeId,
    message: String,
    /// The records to write, parents before children.
    records: Vec<TreeRecord>,
    /// The records that take the change back: the previous records, or the new ones deleted.
    undo: Vec<TreeRecord>,
    /// Site records written in the same commit: a new site's.
    sites: Vec<SiteRecord>,
    /// Sites whose record the take-back removes: a new site's.
    undo_removed_sites: Vec<Uuid>,
    /// The `sites` rows of `sites`, mirrored with exactly the records' values.
    new_sites: Vec<SiteSettings>,
    /// Sites whose record the commit removes: a purged site's.
    removed_sites: Vec<Uuid>,
    /// Site records the take-back writes back.
    undo_sites: Vec<SiteRecord>,
    /// Library records written in the same commit: new libraries'.
    libraries: Vec<LibraryRecord>,
    /// The `libraries` rows of `libraries`, mirrored with exactly the records' values.
    new_libraries: Vec<LibrarySettings>,
    /// Libraries whose record the take-back removes: new libraries'.
    undo_removed_libraries: Vec<Uuid>,
    /// List records written to their independent refs and mirrored with new list nodes.
    new_lists: Vec<ListRecord>,
    /// Records Git already holds that are mirrored with the change: a purge's records purged
    /// before it.
    also_rows: Vec<TreeRecord>,
    /// The `sites` rows locked for the change (see [`NodeChange::sites`]).
    site_rows: Vec<NodeId>,
    /// The deleted site this change purges as a whole (see [`NodeChange::purge_site`]).
    purge_site: Option<NodeId>,
    /// A new site's Owners, Members and Visitors group ids, which its navigation names.
    site_group_ids: Option<[Uuid; 3]>,
    needs_admin: bool,
    needs: Vec<(NodeId, Perms)>,
    /// A new site: its creator becomes a member of its Owners group.
    site_groups: bool,
    document: Option<Editor>,
    events: Vec<NewEvent>,
    /// How many of the last `needs` are places below a folder being deleted.
    needs_below: usize,
    /// `needs` are judged as if the nodes were live (see [`Db::access_as_if_live`]).
    as_if_live: bool,
    /// The files the change deletes.
    deleted: Vec<DocId>,
    /// A database failure must take the whole Git change back before repairing rows.
    take_back_on_failure: bool,
    /// A restored item that had to be renamed, and its name before.
    renamed: Option<(NodeId, String)>,
    /// The files a copy makes, each with its editor.
    copies: Vec<(NodeId, Editor)>,
    /// Other new documents made by a bulk external-source creation.
    documents: Vec<(NodeId, Editor)>,
    /// The source rows committed atomically with a bulk external-source creation.
    external_library: Option<NodeId>,
    source_items: Vec<SourceItem>,
    external_items: Vec<ExternalEntry>,
    /// The versions a copy stores once its tree commit is in, already claimed.
    contents: Option<CopiedContents>,
}

/// The first versions of the files a copy makes, claimed before the copy's tree commit and
/// committed together after it, and what is recorded once they are, or done if they cannot be.
struct CopiedContents {
    /// What to write for each file that has a version.
    versions: Vec<CopiedVersion>,
    /// The claims on their contents, in the same order.
    claims: Vec<ClaimId>,
    /// What the commit message names.
    name: String,
    /// The `node.copied` events, recorded once the versions are committed.
    events: Vec<NewEvent>,
    /// The tree commit's message and the records that take it back (the copies purged).
    message: String,
    undo: Vec<TreeRecord>,
    /// The versions' bytes, reserved against the destination site's quota.
    reservation: Option<Reservation>,
}

/// The first version of one file a copy makes.
struct CopiedVersion {
    doc: DocId,
    file_name: String,
    blob: BlobRef,
    fields: Map<String, Value>,
}

impl Default for Plan {
    /// A change of nothing, for filling in the fields a change leaves as they are.
    fn default() -> Self {
        Plan {
            id: NodeId(Uuid::nil()),
            message: String::new(),
            records: Vec::new(),
            undo: Vec::new(),
            sites: Vec::new(),
            undo_removed_sites: Vec::new(),
            new_sites: Vec::new(),
            removed_sites: Vec::new(),
            undo_sites: Vec::new(),
            libraries: Vec::new(),
            new_libraries: Vec::new(),
            undo_removed_libraries: Vec::new(),
            new_lists: Vec::new(),
            also_rows: Vec::new(),
            site_rows: Vec::new(),
            purge_site: None,
            site_group_ids: None,
            needs_admin: false,
            needs: Vec::new(),
            site_groups: false,
            document: None,
            events: Vec::new(),
            needs_below: 0,
            as_if_live: false,
            deleted: Vec::new(),
            take_back_on_failure: false,
            renamed: None,
            copies: Vec::new(),
            documents: Vec::new(),
            external_library: None,
            source_items: Vec::new(),
            external_items: Vec::new(),
            contents: None,
        }
    }
}

/// Applies `op` for `actor`: judges it under the tree lock (see the module documentation),
/// writes one Git commit, then mirrors it into PostgreSQL with its event. Returns the node as
/// PostgreSQL then holds it. A rename to the same name or a move to the same place changes
/// nothing.
///
/// # Errors
/// `NotFound` when the node, or a parent or destination, is missing, deleted or not visible
/// to `actor`; `Forbidden` when they lack a permission (a site needs an administrator, a
/// library, list, or a rename of either `manage_site` on the site, a folder `add` on the place it goes
/// into, a rename `edit`, a move `edit` on what moves and `add` on where it goes, a deletion
/// `delete`, a folder's deletion also on every place below it with permissions of its own,
/// `ForbiddenBelow` otherwise, a list's `manage_site` on the site, a library's `manage_site` on the site and `delete` on every
/// place below it with permissions of its own); `Archived` in place of `Forbidden` (and of
/// `ForbiddenBelow`) when the node's site is archived; `InvalidName`, `WrongExtension` or `NameTaken` for a name;
/// `WrongPlace` for a kind that cannot go there or cannot be moved or deleted (and for files,
/// which [`create_document`] creates); `IntoItself` for a move into the node or below it;
/// `IsSite` for deleting a site; `Exists` for an identifier already used; `FoldersOff` for a
/// new folder in a library whose folders are off, a folder copied into one, or a folder moved
/// into one from elsewhere; `BlockedFileType` or `FileTooLarge` for a file the policies of
/// the library it would go into refuse (see [`check_policies`]): a renamed file's new name, a
/// file moved into another library (or each file below a folder moved there) and every file a
/// copy makes; `Held` for a copy of a file whose latest version the malware scanner holds
/// (a copy from a template too, see [`plan_from_template`]);
/// `OutOfStep` while the tree needs repair; otherwise the Git or database error.
/// A restore is never refused for a policy: a file whose type is now refused is restored, and
/// its listings mark it.
///
/// A deletion takes a folder with every live item below it to the first stage of the site's
/// recycle bin, as one entry, in one commit, and answers every file it deleted. The recycle
/// bin's operations take an entry (`NotFound` for anything else, or for an entry the person
/// may not see): restoring from the first stage and moving on to the second need `delete` on
/// the entry as if it were live ([`Db::access_as_if_live`]); restoring from the second stage
/// and purging (second stage only, `WrongPlace` otherwise) need `manage_site` on the site.
///
/// A restore puts the entry and everything deleted with it back where it was, with its own
/// permissions as they were (links revoked by the deletion stay revoked). A folder above it
/// still in the bin is restored too, that folder alone (`ParentInBin` unless the person may
/// restore it); what was deleted with such a folder stays in the bin, as entries of its own.
/// Under a purged folder the entry goes to the top of its library. A name taken meanwhile gets
/// ` (2)`, ` (3)` … before its extension, and the answer says so. A purge erases, once it has
/// committed, each content its files' versions named that nothing names any more.
///
/// A copy needs `view` on what is copied and `add` on where it goes (`IntoItself` for a folder
/// into itself or below itself). It makes new items with new identifiers that inherit their
/// access from where they go (no permissions or links are copied), holding the latest saved
/// version of each file and nothing of its history: the folder (with every live item below it
/// the person may view) in one tree commit, then the first versions of all its files in one
/// checkpoint commit, their contents claimed before either; their bytes are first reserved
/// against the quota of the site they go to (`QuotaExceeded` when it has no room, before
/// anything is committed). Refused characters in the name
/// become `_` and a name taken there gets ` (2)`, ` (3)` …; the answer says so. View on every
/// item copied is judged again with the change, so view lost meanwhile refuses it. A file Git
/// holds without a document row is left out. If the versions cannot be committed after the
/// items were, the copy is taken back (its items purged, in no bin) and the Git error is
/// answered; its `node.copied` events are recorded only once the versions are committed.
pub async fn apply(state: &AppState, actor: &User, op: TreeOp) -> Result<Applied, AccessError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    let db = state.db();
    let id = match &op {
        TreeOp::Create { id, .. }
        | TreeOp::Rename { id, .. }
        | TreeOp::Move { id, .. }
        | TreeOp::Delete { id }
        | TreeOp::Restore { id }
        | TreeOp::ToSecondStage { id }
        | TreeOp::Purge { id }
        | TreeOp::Copy { id, .. }
        | TreeOp::FromTemplate { library: id, .. } => *id,
    };
    let plan = match op {
        TreeOp::Create {
            parent,
            kind,
            name,
            id,
        } => plan_create(state, actor, parent, kind, &name, id, LibraryKind::Document).await?,
        TreeOp::Rename { id, name } => plan_rename(state, actor, id, &name).await?,
        TreeOp::Move { id, parent } => plan_move(state, actor, id, parent).await?,
        TreeOp::Delete { id } => Some(plan_delete(state, actor, id).await?),
        TreeOp::Restore { id } => Some(plan_restore(state, actor, id).await?),
        TreeOp::ToSecondStage { id } => Some(plan_to_second_stage(state, actor, id).await?),
        TreeOp::Purge { id } => Some(plan_purge(state, Some(actor), id).await?),
        TreeOp::Copy { id, parent, name } => {
            Some(plan_copy(state, actor, id, parent, name.as_deref(), false).await?)
        }
        TreeOp::FromTemplate {
            library,
            template,
            parent,
            name,
        } => Some(plan_from_template(state, actor, library, template, parent, name).await?),
    };
    let (deleted, renamed, id) = match plan {
        Some(mut plan) => {
            let deleted = std::mem::take(&mut plan.deleted);
            let renamed = plan.renamed.take();
            let contents = plan.contents.take();
            let target = plan.id;
            match commit(state, Some(actor), plan).await {
                Ok(done) => erase_released(state, done).await,
                Err(e) => {
                    if let Some(contents) = contents {
                        state.blobs().settle_all(db, &contents.claims, None).await;
                        if let Some(reservation) = contents.reservation {
                            release(db, reservation).await;
                        }
                    }
                    return Err(e);
                }
            }
            if let Some(contents) = contents {
                store_copied(state, actor, contents).await?;
            }
            (deleted, renamed, target)
        }
        None => (Vec::new(), None, id),
    };
    let node = db.node(id).await?.ok_or(AccessError::NotFound)?;
    Ok(Applied {
        node,
        deleted,
        renamed,
    })
}

/// Moves every live direct child of a connected share library to the recycle bin in one tree
/// commit and one database transaction. The caller has authorised the library operation; child
/// scopes are therefore not re-authorised. A retry is idempotent because only live children are
/// selected, and the source row is deliberately not touched here. The library's
/// `manage_access` is judged again in the transaction.
pub(crate) async fn delete_source_children(
    state: &AppState,
    actor: &User,
    library: NodeId,
) -> Result<usize, AccessError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    let children = state.db().live_children(library).await?;
    if children.is_empty() {
        return Ok(0);
    }
    let tree = read_tree(state.checkpointer()).await.map_err(git_failure)?;
    let stamp = Stamp {
        at: now_text(),
        by: author_of(actor),
    };
    let mut undo = Vec::new();
    let mut records = Vec::new();
    let mut documents = Vec::new();
    let mut events = Vec::new();
    for child in &children {
        let first_record = records.len();
        let before = tree
            .iter()
            .find(|record| record.id == child.id.0)
            .ok_or(AccessError::NotFound)?;
        let subtree = std::iter::once(before)
            .chain(below(&tree, child.id.0))
            .filter(|record| record.deleted.is_none());
        for before in subtree {
            undo.push(before.clone());
            let mut gone = before.clone();
            gone.deleted = Some(stamp.clone());
            gone.deleted_with = Some(child.id.0);
            gone.bin_stage = (before.id == child.id.0).then_some(1);
            if gone.kind == kind_word(NodeKind::Document) {
                let doc = DocId(gone.id);
                documents.push(doc);
                if gone.id != child.id.0 {
                    events.push(NewEvent {
                        kind: "node.deleted",
                        actor: Some(actor.id),
                        subject: None,
                        document: Some(doc),
                        node: Some(NodeId(gone.id)),
                        detail: json!({ "name": gone.name, "with": child.id.0 }),
                    });
                }
            }
            records.push(gone);
        }
        events.push(NewEvent {
            kind: "node.deleted",
            actor: Some(actor.id),
            subject: None,
            document: document_of(child.kind, child.id),
            node: Some(child.id),
            detail: json!({ "name": child.name, "items": records.len() - first_record }),
        });
    }
    let deleted = documents.clone();
    let plan = Plan {
        id: library,
        message: "Disconnect file-share library".to_owned(),
        records,
        undo,
        events,
        deleted,
        // The library-level authorisation is judged again inside the transaction, so a
        // revocation while the disconnect waited for the source turn still stops it. The
        // children are deliberately not re-judged.
        needs: vec![(library, Perms::MANAGE_ACCESS)],
        take_back_on_failure: true,
        ..Plan::default()
    };
    let done = commit(state, Some(actor), plan).await?;
    erase_released(state, done).await;
    for doc in documents {
        state.rooms().send_to(doc, AccessChange::Deleted);
    }
    Ok(children.len())
}

/// Purges the file `doc` for `actor`, an administrator deleting quarantined content (the route
/// checks that): its tree record marked deleted, unless it is in the recycle bin already, and
/// purged, in one commit that skips the bin, mirrored with `node.purged` (`quarantined: true`);
/// then each content its versions named that nothing names any more is erased. Whether it
/// purged it (`false` for a file purged meanwhile, or not a file).
///
/// # Errors
/// `OutOfStep` while the tree needs repair; otherwise the Git or database error.
pub(crate) async fn purge_quarantined(
    state: &AppState,
    actor: &User,
    doc: DocId,
) -> Result<bool, AccessError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    let id: NodeId = doc.into();
    let before = match git_record(state, id).await {
        Ok(record) => record,
        Err(AccessError::NotFound) => return Ok(false),
        Err(e) => return Err(e),
    };
    if before.purged.is_some() || before.kind != kind_word(NodeKind::Document) {
        return Ok(false);
    }
    let stamp = Stamp {
        at: now_text(),
        by: author_of(actor),
    };
    let mut gone = before.clone();
    if gone.deleted.is_none() {
        gone.deleted = Some(stamp.clone());
        gone.deleted_with = Some(id.0);
    }
    gone.purged = Some(stamp);
    gone.bin_stage = None;
    let plan = Plan {
        id,
        message: format!("Purge quarantined file {}", before.name),
        events: vec![NewEvent {
            kind: "node.purged",
            actor: Some(actor.id),
            subject: None,
            document: Some(doc),
            node: Some(id),
            detail: json!({ "name": before.name, "items": 1, "quarantined": true }),
        }],
        records: vec![gone],
        undo: vec![before],
        ..Plan::default()
    };
    let done = commit(state, Some(actor), plan).await?;
    erase_released(state, done).await;
    Ok(true)
}

/// Purges, as the server, every recycle bin entry deleted [`records::BIN_DAYS`] days or more
/// before `now`, whatever its stage: one entry per tree turn, commit and transaction. Answers
/// how many it purged; a failure is logged and the entry left for the next sweep. An entry whose
/// objects a bucket holds has them deleted first (see
/// [`crate::source_write::release_held`]); one the bucket could not be asked for is skipped until
/// its retry time.
pub async fn purge_due(state: &AppState, now: OffsetDateTime) -> usize {
    let due = match state.db().due_for_purge(now).await {
        Ok(due) => due,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return 0;
        }
    };
    let mut purged = 0;
    for id in due {
        // What a bucket holds for the entry goes first. While the bucket cannot be reached the
        // entry waits for its retry time, so an offline bucket is asked once an hour, not at
        // every sweep.
        match state.db().held(id).await {
            Ok(Some(held)) if held.retry_at.is_some_and(|at| at > now) => continue,
            Ok(_) => {}
            Err(e) => {
                eprintln!("sharecraft-server: database failure: {e}");
                continue;
            }
        }
        match crate::source_write::release_held(state, id, now).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                eprintln!("sharecraft-server: could not purge node {}: {e:?}", id.0);
                continue;
            }
        }
        let state = state.clone();
        let done = tokio::spawn(async move {
            let _turn = state.tree_lock().lock().await;
            ensure_in_step(&state).await?;
            let plan = plan_purge(&state, None, id).await?;
            let done = commit(&state, None, plan).await?;
            erase_released(&state, done).await;
            Ok::<_, AccessError>(())
        })
        .await;
        match done {
            Ok(Ok(())) => purged += 1,
            // Purged or restored meanwhile.
            Ok(Err(AccessError::NotFound)) => {}
            Ok(Err(e)) => eprintln!("sharecraft-server: could not purge node {}: {e}", id.0),
            Err(e) => eprintln!("sharecraft-server: a purge did not finish: {e}"),
        }
    }
    if purged > 0 {
        println!("sharecraft-server: purged {purged} recycle bin item(s)");
    }
    purged
}

/// Restores the deleted site `site` for `actor`, an enabled administrator: one commit writing
/// its tree record live again, mirrored with `site.restored`. Nothing else changed when it was
/// deleted, so everything comes back as it was: its bin with each entry's stage and time, its
/// links, groups, members, quota and usage, its settings (an archived site comes back
/// archived) and the hub it joined, if that hub was not purged meanwhile. A name another site
/// took meanwhile gets ` (2)`, ` (3)` …, and the answer says so (`renamed`).
///
/// # Errors
/// `Forbidden` unless `actor` is an enabled administrator; `NotFound` for anything but a site
/// not purged (a site whose purge has started included); `NotDeleted` for a site that is not
/// deleted; `OutOfStep` while the tree needs repair; otherwise the Git or database error.
pub async fn restore_site(
    state: &AppState,
    actor: &User,
    site: NodeId,
) -> Result<Applied, AccessError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    let db = state.db();
    if !is_admin(db, actor).await? {
        return Err(AccessError::Forbidden);
    }
    if !db
        .node(site)
        .await?
        .is_some_and(|n| n.kind == NodeKind::Site)
    {
        return Err(AccessError::NotFound);
    }
    let record = git_record(state, site).await?;
    if record.purged.is_some() || db.site_settings(site).await?.is_some_and(|s| s.purging) {
        return Err(AccessError::NotFound);
    }
    if record.deleted.is_none() {
        return Err(AccessError::NotDeleted);
    }
    let taken: HashSet<String> = db.live_site_names().await?.into_iter().collect();
    let mut back = revived(&record);
    back.name = unique_node_name(&record.name, None, &taken);
    let renamed = (back.name != record.name).then(|| (site, record.name.clone()));
    let plan = Plan {
        id: site,
        message: format!("Restore site {}", record.name),
        events: vec![NewEvent {
            kind: "site.restored",
            actor: Some(actor.id),
            subject: None,
            document: None,
            node: Some(site),
            detail: json!({
                "name": back.name,
                "from_name": renamed.as_ref().map(|(_, from)| from),
            }),
        }],
        records: vec![back],
        undo: vec![record],
        needs_admin: true,
        ..Plan::default()
    };
    commit(state, Some(actor), plan).await?;
    let node = db.node(site).await?.ok_or(AccessError::NotFound)?;
    Ok(Applied {
        node,
        deleted: Vec::new(),
        renamed,
    })
}

/// Purges the deleted site `site` as a whole: by `actor`, an enabled administrator, or by the
/// server (`None`) when its 93 days are up or to finish a purge a stop interrupted. In order:
/// the site is marked `purging`; one commit tombstones every tree record of the site (each
/// marked purged, the live ones deleted with the site too), removes its site record, and clears
/// `joined_hub` in the record of every site that joined it as a hub (see
/// [`crate::sites::released_members`]); one transaction mirrors that and deletes its links,
/// requests, assignments, groups with their memberships, upload sessions and usage row (see
/// [`NodeChange::purge_site`]), recording `site.purged`; then each content its files' versions
/// named that nothing names any more is erased; and `purging` is cleared last. Each step
/// finds what is already done and does the rest, so a purge started again after a stop
/// finishes it.
///
/// # Errors
/// `Forbidden` unless `actor` is an enabled administrator; `NotFound` for anything but a site
/// not yet purged; `NotDeleted` for a site that is not deleted; `OutOfStep` while the tree
/// needs repair; otherwise the Git or database error. A purge refused or failed before Git
/// held it clears `purging` again, so the site stays deleted and can be restored; one that
/// failed after its commit stays marked `purging`, and the sweeper finishes it.
pub async fn purge_site(
    state: &AppState,
    actor: Option<&User>,
    site: NodeId,
) -> Result<(), AccessError> {
    let db = state.db();
    if let Some(actor) = actor
        && !is_admin(db, actor).await?
    {
        return Err(AccessError::Forbidden);
    }
    // Before the tree's turn: ending an upload waits for that upload's own turn.
    if db
        .node(site)
        .await?
        .is_some_and(|n| n.kind == NodeKind::Site && n.deleted)
    {
        crate::sites::end_site_activity(state, site, RemovedReason::Deleted).await;
    }
    let done = {
        let _turn = state.tree_lock().lock().await;
        ensure_in_step(state).await?;
        let node = db
            .node(site)
            .await?
            .filter(|n| n.kind == NodeKind::Site)
            .ok_or(AccessError::NotFound)?;
        if !node.deleted {
            return Err(AccessError::NotDeleted);
        }
        let purging = db.site_settings(site).await?.is_some_and(|s| s.purging);
        let record = git_record(state, site).await?;
        if record.purged.is_some() && !purging {
            return Err(AccessError::NotFound);
        }
        db.set_site_purging(site, true).await?;
        let purged = match plan_purge_site(state, actor, &record).await {
            Ok(plan) => commit(state, actor, plan).await,
            Err(error) => Err(error),
        };
        match purged {
            Ok(done) => done,
            Err(error) => {
                unmark_unstarted_purge(state, site).await;
                return Err(error);
            }
        }
    };
    erase_released(state, done).await;
    db.set_site_purging(site, false).await?;
    Ok(())
}

/// After a purge of `site` was refused or failed, clears its `purging` mark unless Git holds
/// the purge (its tree record is marked purged): a purge whose commit never happened, or was
/// taken back, leaves the site deleted and restorable, while one Git already holds stays
/// marked for the sweeper to finish. If Git cannot be read the mark stays, which is safe.
async fn unmark_unstarted_purge(state: &AppState, site: NodeId) {
    match git_record(state, site).await {
        Ok(record) if record.purged.is_none() => {
            if let Err(e) = state.db().set_site_purging(site, false).await {
                eprintln!(
                    "sharecraft-server: could not clear the purge mark of site {}: {e}",
                    site.0
                );
            }
        }
        Ok(_) => {}
        Err(e) => eprintln!(
            "sharecraft-server: could not read site {} from Git after its purge failed: {e}",
            site.0
        ),
    }
}

/// Works out the purge of the deleted site whose tree record is `site` (see [`purge_site`]).
async fn plan_purge_site(
    state: &AppState,
    actor: Option<&User>,
    site: &TreeRecord,
) -> Result<Plan, AccessError> {
    let store = state.checkpointer();
    let id = NodeId(site.id);
    let tree = read_tree(store).await.map_err(git_failure)?;
    let in_site: Vec<TreeRecord> = tree.into_iter().filter(|r| r.site == site.id).collect();
    let (ordered, orphans) = parents_first(&in_site);
    let stamp = Stamp {
        at: now_text(),
        by: actor.map_or_else(server_author, author_of),
    };
    let mut records = Vec::new();
    let mut undo = Vec::new();
    let mut also_rows = Vec::new();
    for record in ordered.into_iter().chain(orphans) {
        if record.purged.is_some() {
            also_rows.push(record.clone());
            continue;
        }
        undo.push(record.clone());
        let mut gone = record.clone();
        if gone.deleted.is_none() {
            gone.deleted = Some(stamp.clone());
            gone.deleted_with = Some(site.id);
        }
        gone.purged = Some(stamp.clone());
        gone.bin_stage = None;
        records.push(gone);
    }
    let members = crate::sites::released_members(state, id).await?;
    let stored = crate::sites::read_site_record(store, id)
        .await
        .map_err(git_failure)?;
    let mut site_rows: Vec<NodeId> = members.iter().map(|(_, after)| NodeId(after.id)).collect();
    site_rows.push(id);
    site_rows.sort_unstable();
    let new_sites = members
        .iter()
        .map(|(_, after)| crate::sites::settings_of(after))
        .collect::<Result<Vec<_>, _>>()
        .map_err(DbError::new)?;
    let mut undo_sites: Vec<SiteRecord> =
        members.iter().map(|(before, _)| before.clone()).collect();
    undo_sites.extend(stored.iter().cloned());
    Ok(Plan {
        id,
        message: format!("Purge site {}", site.name),
        events: vec![NewEvent {
            kind: "site.purged",
            actor: actor.map(|a| a.id),
            subject: None,
            document: None,
            node: Some(id),
            detail: json!({ "name": site.name, "items": records.len() }),
        }],
        records,
        undo,
        also_rows,
        sites: members.into_iter().map(|(_, after)| after).collect(),
        new_sites,
        removed_sites: stored.map(|record| record.id).into_iter().collect(),
        undo_sites,
        site_rows,
        needs_admin: actor.is_some(),
        purge_site: Some(id),
        ..Plan::default()
    })
}

/// Purges the recycle bin entry `id`, with everything deleted with it, as the server and at any
/// stage: for something the server itself made and must take back (a copy between libraries
/// that failed part way), so its bytes are freed and nothing the person did not delete stays
/// in the bin.
///
/// # Errors
/// `NotFound` unless `id` is in the bin; `OutOfStep` while the tree needs repair; otherwise the
/// Git or database error.
pub(crate) async fn purge_now(state: &AppState, id: NodeId) -> Result<(), AccessError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    let plan = plan_purge(state, None, id).await?;
    let done = commit(state, None, plan).await?;
    erase_released(state, done).await;
    Ok(())
}

/// Removes exactly `ids`, items a copy (or a move) made for `actor` and now takes back, each
/// deleted and purged at once, as the server: no permission of `actor` is needed (the copy
/// needed only `add`), and each removal is recorded as `node.purged` with no actor, `rollback:
/// true` and `for` naming `actor`. An id with a live item below it that is not among `ids` is
/// left, and so is every id above it, so nothing is orphaned; what is in the bin below a removed
/// id (a file the copy made and deleted again when its content could not be stored) is purged
/// with it. Answers the ids removed.
///
/// # Errors
/// `OutOfStep` while the tree needs repair; otherwise the Git or database error (what was
/// removed before it stays removed).
pub(crate) async fn take_back_made(
    state: &AppState,
    actor: &User,
    ids: &[NodeId],
) -> Result<Vec<NodeId>, AccessError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    let tree = read_tree(state.checkpointer()).await.map_err(git_failure)?;
    let wanted: HashSet<Uuid> = ids.iter().map(|id| id.0).collect();
    let live = |r: &TreeRecord| r.deleted.is_none() && r.purged.is_none();
    // An id may go when every live item below it is wanted too.
    let removable: HashSet<Uuid> = tree
        .iter()
        .filter(|r| wanted.contains(&r.id) && live(r))
        .filter(|r| {
            below(&tree, r.id)
                .iter()
                .all(|b| !live(b) || wanted.contains(&b.id))
        })
        .map(|r| r.id)
        .collect();
    let tops: Vec<&TreeRecord> = tree
        .iter()
        .filter(|r| removable.contains(&r.id))
        .filter(|r| r.parent.is_none_or(|parent| !removable.contains(&parent)))
        .collect();
    let mut removed = Vec::new();
    for top in tops {
        let stamp = Stamp {
            at: now_text(),
            by: server_author(),
        };
        let mut undo: Vec<TreeRecord> = vec![top.clone()];
        undo.extend(
            below(&tree, top.id)
                .into_iter()
                .filter(|r| r.purged.is_none())
                .cloned(),
        );
        let mut documents = Vec::new();
        let records: Vec<TreeRecord> = undo
            .iter()
            .map(|r| {
                let mut gone = r.clone();
                if gone.deleted.is_none() {
                    gone.deleted = Some(stamp.clone());
                    gone.deleted_with = Some(top.id);
                }
                gone.purged = Some(stamp.clone());
                gone.bin_stage = None;
                if gone.kind == kind_word(NodeKind::Document) {
                    documents.push(DocId(gone.id));
                }
                gone
            })
            .collect();
        let id = NodeId(top.id);
        let kind = parse_kind(&top.kind).unwrap_or(NodeKind::Folder);
        let plan = Plan {
            id,
            message: format!("Take back {} {}", kind_word(kind), top.name),
            events: vec![NewEvent {
                kind: "node.purged",
                actor: None,
                subject: None,
                document: document_of(kind, id),
                node: Some(id),
                detail: json!({
                    "name": top.name,
                    "items": records.len(),
                    "rollback": true,
                    "for": actor.id.0.to_string(),
                }),
            }],
            records,
            undo,
            ..Plan::default()
        };
        let done = commit(state, None, plan).await?;
        erase_released(state, done).await;
        for doc in documents {
            state.rooms().send_to(doc, AccessChange::Deleted);
        }
        removed.push(id);
        removed.extend(
            below(&tree, top.id)
                .into_iter()
                .filter(|r| removable.contains(&r.id))
                .map(|r| NodeId(r.id)),
        );
    }
    Ok(removed)
}

/// Purges, as the server, every deleted site whose purge a stop interrupted, then every site
/// deleted [`records::BIN_DAYS`] days or more before `now` (see [`purge_site`]), one at a time.
/// Answers how many it purged; a failure is logged and the site left for the next sweep.
pub async fn purge_due_sites(state: &AppState, now: OffsetDateTime) -> usize {
    let due = match state.db().sites_to_purge(now).await {
        Ok(due) => due,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return 0;
        }
    };
    let mut purged = 0;
    for site in due {
        let state = state.clone();
        // On its own task, so that a sweep stopped midway still finishes the site it is on.
        let done = tokio::spawn(async move { purge_site(&state, None, site).await }).await;
        match done {
            Ok(Ok(())) => purged += 1,
            // Restored or purged meanwhile.
            Ok(Err(AccessError::NotFound | AccessError::NotDeleted)) => {}
            Ok(Err(e)) => eprintln!("sharecraft-server: could not purge site {}: {e}", site.0),
            Err(e) => eprintln!("sharecraft-server: a site purge did not finish: {e}"),
        }
    }
    if purged > 0 {
        println!("sharecraft-server: purged {purged} deleted site(s)");
    }
    purged
}

/// Creates the file `id` named `name`, opened in `editor`, in the library or folder `parent`:
/// its tree record in one Git commit, then its node and `documents` row with one
/// `document.created` event (saying it was uploaded, with its size, when `uploaded` gives one).
/// The file has no grants of its own: it inherits.
///
/// # Errors
/// As [`apply`] for a create: `NotFound`, `Forbidden` unless `actor` has `add` on
/// `parent`, `WrongPlace` unless `parent` is a library or folder, `InvalidName`,
/// `WrongExtension`, `BlockedFileType`, `FileTooLarge` (for the `uploaded` size), `NameTaken`,
/// `Exists`, `OutOfStep`, or the Git or database error.
pub async fn create_document(
    state: &AppState,
    actor: &User,
    parent: NodeId,
    id: DocId,
    name: &str,
    editor: Editor,
    uploaded: Option<u64>,
) -> Result<Document, AccessError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    let db = state.db();
    let name = new_document_name(db, actor, parent, name, editor, uploaded).await?;
    let node = NodeId(id.0);
    unused(state, node).await?;
    let parent_record = git_record(state, parent).await?;
    let record = new_record(
        node,
        NodeKind::Document,
        Some(parent),
        parent_record.site,
        &name,
        author_of(actor),
    );
    let detail = match uploaded {
        Some(bytes) => json!({
            "name": name,
            "editor": editor.id(),
            "uploaded": true,
            "bytes": bytes,
        }),
        None => json!({ "name": name, "editor": editor.id() }),
    };
    let plan = Plan {
        id: node,
        message: format!("Create file {name}"),
        undo: vec![deleted(&record, author_of(actor))],
        records: vec![record],
        needs_admin: false,
        needs: vec![(parent, Perms::ADD)],
        site_groups: false,
        document: Some(editor),
        events: vec![NewEvent {
            kind: "document.created",
            actor: Some(actor.id),
            subject: None,
            document: Some(id),
            node: Some(node),
            detail,
        }],
        ..Plan::default()
    };
    commit(state, Some(actor), plan).await?;
    db.document(id)
        .await?
        .ok_or_else(|| DbError::new("the new document was not recorded").into())
}

/// One folder or external document created by a source listing. `editor` is `None` for a
/// folder. Entries in a batch are parent before child.
#[derive(Clone, Debug)]
pub(crate) struct ExternalNodeCreate {
    pub id: NodeId,
    pub parent: NodeId,
    pub name: String,
    pub path: String,
    pub repository_path: String,
    pub size: u64,
    pub mtime_ns: i64,
    /// The entry's own change tag; None builds it from size and mtime_ns.
    pub tag: Option<String>,
    pub editor: Option<Editor>,
    /// The identity the store gives the item, recorded with it.
    pub remote_id: Option<String>,
}

/// The node ids Git holds at the start of a share apply, after any pending tree repair. A
/// caller carries this set across its count-bounded batches and adds each committed id.
pub(crate) async fn external_tree_ids(state: &AppState) -> Result<HashSet<Uuid>, AccessError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    Ok(read_tree(state.checkpointer())
        .await
        .map_err(git_failure)?
        .into_iter()
        .map(|record| record.id)
        .collect())
}

/// Creates a parent-before-child batch of folders and external documents in one Git commit,
/// then mirrors all node, document, source-item and event rows in one PostgreSQL transaction.
/// The files have no versions and every node inherits permissions from its parent.
pub(crate) async fn create_external_nodes(
    state: &AppState,
    actor: &User,
    library: NodeId,
    creates: &[ExternalNodeCreate],
    existing_git: &HashSet<Uuid>,
) -> Result<(), AccessError> {
    if creates.is_empty() {
        return Ok(());
    }
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    let db = state.db();
    let (_, library_access) = visible(db, actor, library).await?;
    require(&library_access, Perms::ADD)?;

    let author = author_of(actor);
    let ids: Vec<NodeId> = creates.iter().map(|create| create.id).collect();
    let distinct: HashSet<NodeId> = ids.iter().copied().collect();
    if distinct.len() != ids.len() || db.any_node_id_used(&ids).await? {
        return Err(AccessError::Exists);
    }
    if ids.iter().any(|id| existing_git.contains(&id.0)) {
        return Err(AccessError::Exists);
    }
    let mut records = Vec::with_capacity(creates.len());
    let mut undo = Vec::with_capacity(creates.len());
    let mut documents = Vec::new();
    let mut events = Vec::with_capacity(creates.len());
    let mut folders = Vec::new();
    let mut external = Vec::new();
    let mut made: HashMap<NodeId, TreeRecord> = HashMap::new();
    let mut names: HashMap<NodeId, HashSet<String>> = HashMap::new();
    let mut needs: Vec<(usize, NodeId)> = Vec::new();

    for create in creates {
        let (parent_kind, site, parent_is_new) = match made.get(&create.parent) {
            Some(parent) => (
                parse_kind(&parent.kind).ok_or(AccessError::WrongPlace)?,
                parent.site,
                true,
            ),
            None => {
                let (parent, access) = visible(db, actor, create.parent).await?;
                require(&access, Perms::ADD)?;
                needs.push((create.path.matches('/').count(), create.parent));
                (parent.kind, parent.site.0, false)
            }
        };
        if !matches!(parent_kind, NodeKind::Library | NodeKind::Folder) {
            return Err(AccessError::WrongPlace);
        }
        let (kind, name) = match create.editor {
            Some(editor) => {
                let name = validate_document_name(&create.name, editor)?.to_owned();
                check_policies(db, library, &name, Some(create.size)).await?;
                (NodeKind::Document, name)
            }
            None => {
                if folders_off(db, library).await? {
                    return Err(AccessError::FoldersOff);
                }
                (
                    NodeKind::Folder,
                    validate_node_name(&create.name)?.to_owned(),
                )
            }
        };
        if let Entry::Vacant(slot) = names.entry(create.parent) {
            let existing = if parent_is_new {
                HashSet::new()
            } else {
                db.live_child_names(create.parent)
                    .await?
                    .into_iter()
                    .collect()
            };
            slot.insert(existing);
        }
        let taken = names
            .get_mut(&create.parent)
            .ok_or_else(|| DbError::new("the batch parent has no name set"))?;
        if !taken.insert(name.to_lowercase()) {
            return Err(AccessError::NameTaken);
        }
        let record = new_record(
            create.id,
            kind,
            Some(create.parent),
            site,
            &name,
            author.clone(),
        );
        undo.push(deleted(&record, author.clone()));
        if let Some(editor) = create.editor {
            documents.push((create.id, editor));
            events.push(NewEvent {
                kind: "document.created",
                actor: Some(actor.id),
                subject: None,
                document: Some(DocId(create.id.0)),
                node: Some(create.id),
                detail: json!({
                    "name": name,
                    "editor": editor.id(),
                    "uploaded": true,
                    "bytes": create.size,
                }),
            });
            external.push(ExternalEntry {
                node: create.id,
                path: create.path.clone(),
                repository_path: create.repository_path.clone(),
                size: create.size,
                mtime_ns: create.mtime_ns,
                tag: create.tag.clone(),
                remote_id: create.remote_id.clone(),
            });
        } else {
            events.push(created_event(actor.id, &record));
            folders.push(SourceItem {
                node: create.id,
                path: create.path.clone(),
                repository_path: create.repository_path.clone(),
                blob_sha: None,
                size: i64::try_from(create.size).unwrap_or(i64::MAX),
                remote_id: create.remote_id.clone(),
            });
        }
        made.insert(create.id, record.clone());
        records.push(record);
    }
    needs.sort_unstable_by_key(|(depth, id)| (*depth, id.0));
    needs.dedup_by_key(|(_, id)| *id);
    let needs: Vec<(NodeId, Perms)> = needs.into_iter().map(|(_, id)| (id, Perms::ADD)).collect();
    let plan = Plan {
        id: creates.first().map_or(library, |create| create.id),
        message: format!("Create {} file-share items", creates.len()),
        records,
        undo,
        needs,
        documents,
        events,
        external_library: Some(library),
        source_items: folders,
        external_items: external,
        ..Plan::default()
    };
    commit(state, Some(actor), plan).await.map(drop)
}

/// Checks that `actor` may create a file named `name`, opened in `editor`, of `size` bytes
/// when known, in `parent` now: the checks [`create_document`] makes first, without taking the
/// tree's turn. An upload makes them before reading its body, so a request that would be
/// refused stores nothing; [`create_document`] makes them again.
///
/// # Errors
/// `NotFound`, `Forbidden` unless `actor` has `add` on `parent`, `WrongPlace`, `InvalidName`,
/// `WrongExtension`, `BlockedFileType`, `FileTooLarge`, `NameTaken`, or the database error.
pub async fn check_create_document(
    state: &AppState,
    actor: &User,
    parent: NodeId,
    name: &str,
    editor: Editor,
    size: Option<u64>,
) -> Result<(), AccessError> {
    new_document_name(state.db(), actor, parent, name, editor, size)
        .await
        .map(|_| ())
}

/// The file policies that hold where `place` is: the settings of the library it is in (or is)
/// and the organisation's; `None` outside any library.
pub(crate) async fn policies_at(
    db: &Db,
    place: NodeId,
) -> Result<Option<(LibrarySettings, OrgPolicy)>, AccessError> {
    let Some(library) = db.library_of(place).await? else {
        return Ok(None);
    };
    let settings = db
        .library_settings(library)
        .await?
        .unwrap_or_else(|| LibrarySettings::defaults(library));
    Ok(Some((settings, db.org_policy().await?)))
}

/// Checks a file named `name`, of `size` bytes when known, in or going into `place` against
/// the file policies there (see [`records::check_name`] and [`records::check_size`]):
/// `BlockedFileType` or `FileTooLarge`.
///
/// # Errors
/// `BlockedFileType`, `FileTooLarge`, or the database error.
pub(crate) async fn check_policies(
    db: &Db,
    place: NodeId,
    name: &str,
    size: Option<u64>,
) -> Result<(), AccessError> {
    if let Some((library, org)) = policies_at(db, place).await? {
        check_name(name, &library, &org)?;
        if let Some(size) = size {
            check_size(size, &library)?;
        }
    }
    Ok(())
}

/// `name`, or the first of `name (2)`, `name (3)` … (before the extension) that no undeleted
/// item in `parent` has, ignoring case: the name to suggest when `name` is taken there.
///
/// # Errors
/// The database error.
pub async fn suggest_name(
    db: &Db,
    parent: NodeId,
    name: &str,
    editor: Editor,
) -> Result<String, DbError> {
    let taken: HashSet<String> = db.live_child_names(parent).await?.into_iter().collect();
    Ok(unique_name(name, editor, &taken))
}

/// The name a new file `name` (of `size` bytes, when known) in `parent` would have, once
/// `actor` is found to have `add` on `parent`, a library or folder, the name to be acceptable
/// for `editor`, the file to pass the file policies there, and the name to be free there.
async fn new_document_name(
    db: &Db,
    actor: &User,
    parent: NodeId,
    name: &str,
    editor: Editor,
    size: Option<u64>,
) -> Result<String, AccessError> {
    let name = validate_document_name(name, editor)?.to_owned();
    let parent_node = visible(db, actor, parent).await?;
    if !matches!(parent_node.0.kind, NodeKind::Library | NodeKind::Folder) {
        return Err(AccessError::WrongPlace);
    }
    require(&parent_node.1, Perms::ADD)?;
    check_policies(db, parent, &name, size).await?;
    if !db.name_free(parent, &name, None).await? {
        return Err(AccessError::NameTaken);
    }
    Ok(name)
}

/// What moving the tree records into their sub-folders did, as the start-up line says it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moved(pub TreeMove);

impl fmt::Display for Moved {
    /// One clause: how many records moved, and how many were found at both places.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let TreeMove { moved, duplicates } = self.0;
        if moved == 0 && duplicates == 0 {
            return f.write_str("no records to move into sub-folders");
        }
        write!(f, "{moved} records moved into sub-folders")?;
        if duplicates > 0 {
            write!(
                f,
                ", {duplicates} found at both places, the later of each kept"
            )?;
        }
        Ok(())
    }
}

/// Moves the tree records still at `tree/<id>.json`, where servers before the sub-folders
/// wrote them, into `tree/<xx>/<id>.json`: one commit by "ShareCraft" that moves
/// `refs/sharecraft/tree` and no document ref. Runs at start, before [`reconcile`]; a second
/// start moves nothing. The move is one way: back up the library before upgrading.
///
/// # Errors
/// The Git error (`Unsupported` for a store without a tree).
pub async fn move_records(store: Arc<dyn Checkpointer>) -> Result<Moved, TreeError> {
    let author = server_author();
    let moved = tokio::task::spawn_blocking(move || store.move_tree_records(&author))
        .await
        .map_err(|e| CheckpointError::Git(GitError::new(e)))??;
    Ok(Moved(moved))
}

/// Brings PostgreSQL's nodes up to date with Git: every record whose row is missing or
/// differs (kind, parent, site, name, whether it is deleted, and its recycle bin state: what
/// it was deleted with, its stage, whether it is purged) is written, parents before
/// children, with the matching `node.*` event marked `"repaired": true`. A record that cannot
/// be written, or that does not lead up to a site, does not stop the others; it is listed in
/// the report.
///
/// # Errors
/// The Git error if the tree cannot be read (`Unsupported` for a store without a tree), or the
/// database error if the nodes cannot be listed.
pub async fn reconcile(store: Arc<dyn Checkpointer>, db: &Db) -> Result<TreeReport, TreeError> {
    let records = read_tree(&store).await?;
    let existing: HashMap<NodeId, NodeRow> = db
        .node_rows()
        .await?
        .into_iter()
        .map(|row| (row.id, row))
        .collect();
    let mut report = TreeReport {
        nodes: records.len(),
        ..TreeReport::default()
    };
    let (ordered, orphans) = parents_first(&records);
    for record in orphans {
        report.failed.push((
            record.id,
            "the node does not lead up to a site in Git".to_owned(),
        ));
    }
    let mut failed: HashSet<Uuid> = report.failed.iter().map(|(id, _)| *id).collect();
    for record in ordered {
        if record.parent.is_some_and(|p| failed.contains(&p)) {
            failed.insert(record.id);
            report
                .failed
                .push((record.id, "its parent could not be written".to_owned()));
            continue;
        }
        match repair(db, record, existing.get(&NodeId(record.id))).await {
            Ok(true) => report.updated = report.updated.saturating_add(1),
            Ok(false) => {}
            Err(error) => {
                failed.insert(record.id);
                report.failed.push((record.id, error));
            }
        }
    }
    Ok(report)
}

/// Places the documents recorded before the content tree into it, and moves their grants onto
/// it. Runs only when a document has no node, a grant is still in `document_access`, or a site
/// lacks its three groups; otherwise returns `None`.
///
/// Documents without a node go into the Documents library of the Home site, both created (by
/// "ShareCraft", in the same commit as the documents' records) unless an earlier adoption made
/// them. A refused character in a name becomes `_`; a name already used in the library gets
/// ` (2)`, ` (3)` … before its extension; the `documents` row takes the new name. Then, in one
/// transaction, the nodes are written, every site lacking its groups gets them (with no
/// members: administrators, who have every permission, fill them), every document with grants
/// of its own becomes a scope with those grants, and one `tree.adopted` event records the
/// counts.
///
/// If the commit was written and the transaction was not, the next start's [`reconcile`]
/// writes the nodes and this moves the grants.
///
/// # Errors
/// `NoAdministrator`, before anything is written, if no enabled administrator exists; the Git
/// or database error otherwise.
pub async fn adopt_flat_documents(
    store: Arc<dyn Checkpointer>,
    db: &Db,
) -> Result<Option<Adopted>, TreeError> {
    if !db.adoption_pending().await? {
        return Ok(None);
    }
    let users = db.users().await?;
    if !users.iter().any(|u| u.is_admin && !u.disabled) {
        return Err(TreeError::NoAdministrator);
    }
    let unplaced = db.unplaced_documents().await?;
    let tree = read_tree(&store).await?;
    let home = find_home(&tree);
    if unplaced.is_empty() {
        let done = db
            .finish_adoption(&[], home.map(|(site, _)| site), 0, 0)
            .await
            .map_err(access_to_db)?;
        return Ok(Some(Adopted {
            site: home.map(|(site, _)| site),
            library: home.map(|(_, library)| library),
            scopes: done.scopes,
            grants: done.grants,
            ..Adopted::default()
        }));
    }

    let server = server_author();
    let now = now_text();
    let mut records = Vec::new();
    let (site, library, mut taken) = match home {
        Some((site, library)) => {
            let taken = tree
                .iter()
                .filter(|r| r.parent == Some(library.0) && r.deleted.is_none())
                .map(|r| r.name.to_lowercase())
                .collect();
            (site, library, taken)
        }
        None => {
            let site = NodeId(Uuid::new_v4());
            let library = NodeId(Uuid::new_v4());
            records.push(new_record(
                site,
                NodeKind::Site,
                None,
                site.0,
                HOME_SITE,
                server.clone(),
            ));
            records.push(new_record(
                library,
                NodeKind::Library,
                Some(site),
                site.0,
                LIBRARY_NAME,
                server.clone(),
            ));
            (site, library, HashSet::new())
        }
    };
    let names: HashMap<UserId, String> = users.into_iter().map(|u| (u.id, u.name)).collect();
    let mut renamed = 0usize;
    for item in &unplaced {
        let document = &item.document;
        let name = unique_name(
            &clean_name(&document.name, document.editor),
            document.editor,
            &taken,
        );
        taken.insert(name.to_lowercase());
        if name != document.name {
            renamed = renamed.saturating_add(1);
        }
        let creator = document
            .created_by
            .and_then(|id| names.get(&id).map(|name| (id, name)))
            .map_or_else(server_author, |(id, name)| Author {
                id: id.0.to_string(),
                name: credited_name(name),
            });
        let mut record = new_record(
            NodeId(document.id.0),
            NodeKind::Document,
            Some(library),
            site.0,
            &name,
            creator,
        );
        record.created.at = item
            .created_at
            .format(&Rfc3339)
            .unwrap_or_else(|_| now.clone());
        records.push(record);
    }
    let rows = records
        .iter()
        .map(to_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(DbError::new)?;
    let message = format!(
        "Adopt {} existing documents into {HOME_SITE}",
        unplaced.len()
    );
    write_tree(&store, server, message, records).await?;
    let done = db
        .finish_adoption(&rows, Some(site), unplaced.len(), renamed)
        .await
        .map_err(access_to_db)?;
    Ok(Some(Adopted {
        site: Some(site),
        library: Some(library),
        documents: unplaced.len(),
        renamed,
        scopes: done.scopes,
        grants: done.grants,
    }))
}

/// Refuses tree changes while the tree is out of step, unless the take-backs that could not be
/// written now are, and a reconcile of the whole tree, then of the site and library records
/// (see [`crate::sites::reconcile`]; skipped for a store that keeps none), then succeeds.
pub(crate) async fn ensure_in_step(state: &AppState) -> Result<(), AccessError> {
    let flag = state.tree_out_of_step();
    if !flag.load(Ordering::SeqCst) {
        return Ok(());
    }
    if !write_pending_undos(state).await {
        return Err(AccessError::OutOfStep);
    }
    match reconcile(Arc::clone(state.checkpointer()), state.db()).await {
        Ok(report) if report.failed.is_empty() => {}
        Ok(report) => {
            eprintln!("sharecraft-server: the content tree is still out of step: {report}");
            return Err(AccessError::OutOfStep);
        }
        Err(e) => {
            eprintln!("sharecraft-server: the content tree is still out of step: {e}");
            return Err(AccessError::OutOfStep);
        }
    }
    match crate::sites::reconcile(Arc::clone(state.checkpointer()), state.db()).await {
        Ok(report) if report.failed.is_empty() => {}
        Err(TreeError::Git(CheckpointError::Unsupported)) => {}
        Ok(report) => {
            eprintln!("sharecraft-server: the site records are still out of step: {report}");
            return Err(AccessError::OutOfStep);
        }
        Err(e) => {
            eprintln!("sharecraft-server: the site records are still out of step: {e}");
            return Err(AccessError::OutOfStep);
        }
    }
    flag.store(false, Ordering::SeqCst);
    Ok(())
}

/// Writes `plan` to Git, then mirrors it into PostgreSQL. If PostgreSQL refuses it (the
/// person's access changed meanwhile, or a name was taken outside this server's lock), or the
/// database fails before the change was judged allowed (`Unjudged`), the commit is taken back
/// by a second one and the error answered; nothing is repaired from Git. If the database fails
/// after the change was judged allowed, the nodes are reconciled from Git once (a new file is
/// first taken back, as Git does not hold its editor); if that fails too, the tree is marked
/// out of step. A purge statement failure is taken back so its live-log cleanup remains in the
/// same transaction. When COMMIT's outcome is unknown, Git is kept and the tree is marked out
/// of step for [`ensure_in_step`] to reconcile. A take-back that cannot be written also marks
/// the tree out of step, and is kept to be written before the next reconcile.
///
/// `actor` is `None` for a change the server makes on its own (a purge when an item's time in
/// the bin is up), credited to "ShareCraft" and judged by nobody. Answers what PostgreSQL
/// released (see [`erase_released`]).
async fn commit(
    state: &AppState,
    actor: Option<&User>,
    plan: Plan,
) -> Result<NodesApplied, AccessError> {
    let store = state.checkpointer();
    let author = actor.map_or_else(server_author, author_of);
    let rows = plan
        .records
        .iter()
        .chain(&plan.also_rows)
        .map(to_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(DbError::new)?;
    let purges_live_logs = rows
        .iter()
        .any(|row| row.kind == NodeKind::Document && row.purged_at.is_some());
    let purged_lists = rows
        .iter()
        .filter(|row| row.kind == NodeKind::List && row.purged_at.is_some())
        .map(|row| row.id.0)
        .collect::<Vec<_>>();
    let undo = Undo {
        records: plan.undo.clone(),
        sites: plan.undo_sites.clone(),
        removed_sites: plan.undo_removed_sites.clone(),
        removed_libraries: plan.undo_removed_libraries.clone(),
        ..Undo::default()
    };
    // A purge resumed after Git recorded it has nothing left to write there.
    let writes = !(plan.records.is_empty()
        && plan.sites.is_empty()
        && plan.removed_sites.is_empty()
        && plan.libraries.is_empty());
    if writes {
        let written = Undo {
            records: plan.records.clone(),
            sites: plan.sites.clone(),
            removed_sites: plan.removed_sites.clone(),
            libraries: plan.libraries.clone(),
            ..Undo::default()
        };
        if written.tree_only() {
            write_tree(store, author.clone(), plan.message.clone(), written.records).await
        } else {
            write_records(store, author.clone(), plan.message.clone(), written).await
        }
        .map_err(git_failure)?;
    }
    for list in &plan.new_lists {
        if let Err(error) =
            write_list_record(store, author.clone(), plan.message.clone(), list.clone()).await
        {
            let taken_back =
                take_back_all(state, author.clone(), &plan.message, undo.clone()).await;
            let ids: Vec<Uuid> = plan.records.iter().map(|record| record.id).collect();
            let repaired = repair_ids(state, &ids).await;
            if !(taken_back && repaired) {
                state.tree_out_of_step().store(true, Ordering::SeqCst);
            }
            return Err(git_failure(error));
        }
    }
    let site_ids: Vec<NodeId> = plan.sites.iter().map(|r| NodeId(r.id)).collect();
    let library_ids: Vec<NodeId> = plan.libraries.iter().map(|r| NodeId(r.id)).collect();
    let actor_id = actor.map(|a| a.id);
    let applied = state
        .db()
        .apply_nodes(NodeChange {
            rows: &rows,
            events: tag_events(plan.events),
            actor: actor_id,
            needs_admin: plan.needs_admin,
            needs: &plan.needs,
            site_groups: if plan.site_groups { actor_id } else { None },
            document: plan.document,
            copies: &plan.copies,
            documents: &plan.documents,
            external_library: plan.external_library,
            source_items: &plan.source_items,
            external_items: &plan.external_items,
            bulk_create: plan.external_library.is_some(),
            needs_below: plan.needs_below,
            as_if_live: plan.as_if_live,
            sites: &plan.site_rows,
            new_sites: &plan.new_sites,
            site_group_ids: plan.site_group_ids,
            purge_site: plan.purge_site,
            libraries: &[],
            new_libraries: &plan.new_libraries,
            new_lists: &plan.new_lists,
        })
        .await;
    match applied {
        Ok(done) => {
            for list in purged_lists {
                state.lists_cache().invalidate_list(list).await;
            }
            Ok(done)
        }
        Err(AccessError::CommitOutcomeUnknown(error)) => {
            eprintln!(
                "sharecraft-server: tree change to node {} may or may not be in the database: \
                 {error}",
                plan.id.0
            );
            state.tree_out_of_step().store(true, Ordering::SeqCst);
            Err(AccessError::CommitOutcomeUnknown(error))
        }
        Err(AccessError::Db(error)) => {
            eprintln!(
                "sharecraft-server: tree change to node {} is in Git but not in the database: \
                 {error}",
                plan.id.0
            );
            if purges_live_logs {
                if !take_back_all(state, author, &plan.message, undo).await {
                    state.tree_out_of_step().store(true, Ordering::SeqCst);
                }
                return Err(AccessError::Db(error));
            }
            // Git does not hold a new file's editor: new files are taken back.
            // An external creation batch is one logical operation even when it contains only
            // folders. Never repair part of a refused batch node by node: remove the whole Git
            // batch, leaving the next listing to retry it atomically.
            let taken_back = if plan.take_back_on_failure || plan.external_library.is_some() {
                take_back_all(state, author.clone(), &plan.message, undo).await
            } else {
                (plan.document.is_none() && plan.copies.is_empty() && plan.documents.is_empty())
                    || take_back_all(state, author.clone(), &plan.message, undo).await
            };
            let ids: Vec<Uuid> = plan
                .records
                .iter()
                .chain(&plan.also_rows)
                .map(|r| r.id)
                .collect();
            let repaired = repair_ids(state, &ids).await
                && crate::sites::repair_sites(state, &site_ids).await
                && crate::libraries::repair_libraries(state, &library_ids).await;
            if !(taken_back && repaired) {
                state.tree_out_of_step().store(true, Ordering::SeqCst);
            }
            Err(AccessError::Db(error))
        }
        Err(refused) => {
            if let AccessError::Unjudged(error) = &refused {
                eprintln!(
                    "sharecraft-server: tree change to node {} could not be judged, so it is \
                     taken back: {error}",
                    plan.id.0
                );
            }
            if writes && !take_back_all(state, author, &plan.message, undo).await {
                state.tree_out_of_step().store(true, Ordering::SeqCst);
            }
            Err(refused)
        }
    }
}

/// Erases, once a purge has committed, each content the versions of its files named that
/// nothing names any more (and no write holds), and adds to each of its `node.purged` events
/// the bytes this freed (`bytes_freed`). Nothing is erased while a flag says the content rows
/// may be incomplete; the sweeper erases it after the rebuild. Failures are logged.
async fn erase_released(state: &AppState, done: NodesApplied) {
    if done.purge_events.is_empty() && done.released.is_empty() {
        return;
    }
    let db = state.db();
    let mut freed: u64 = 0;
    let erasing = match db.blob_refs_flagged().await {
        Ok(flagged) => !flagged,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            false
        }
    };
    if erasing {
        for blob in &done.released {
            match state.blobs().erase_if_unreferenced(db, &blob.sha256).await {
                Ok(true) => freed = freed.saturating_add(blob.size),
                Ok(false) => {}
                Err(e) => eprintln!("sharecraft-server: cannot erase purged content: {e}"),
            }
        }
    }
    for event in done.purge_events {
        if let Err(e) = db
            .add_event_detail(event, "bytes_freed", json!(freed))
            .await
        {
            eprintln!("sharecraft-server: database failure: {e}");
        }
    }
}

/// Writes `undo` as a second commit, taking back the change `message` describes. Returns
/// whether it was written; if not, it is kept to be written before the next reconcile.
async fn take_back(state: &AppState, author: Author, message: &str, undo: Vec<TreeRecord>) -> bool {
    let undo = Undo {
        records: undo,
        ..Undo::default()
    };
    take_back_all(state, author, message, undo).await
}

/// Writes `undo`, tree and site records together, as a second commit taking back the change
/// `message` describes. Returns whether it was written; if not, it is kept to be written
/// before the next reconcile.
pub(crate) async fn take_back_all(
    state: &AppState,
    author: Author,
    message: &str,
    undo: Undo,
) -> bool {
    let pending = PendingUndo {
        author,
        message: format!("Undo: {message}"),
        undo,
    };
    match write_undo(state, &pending).await {
        Ok(()) => true,
        Err(e) => {
            eprintln!("sharecraft-server: could not take back a tree change in Git: {e}");
            pending_undos(state).push(pending);
            false
        }
    }
}

/// Writes the take-backs kept by [`take_back`], oldest first. Returns whether all were written;
/// the first that fails and those after it stay kept.
async fn write_pending_undos(state: &AppState) -> bool {
    let kept = std::mem::take(&mut *pending_undos(state));
    let mut kept = kept.into_iter();
    while let Some(pending) = kept.next() {
        if let Err(e) = write_undo(state, &pending).await {
            eprintln!("sharecraft-server: still could not take back a tree change in Git: {e}");
            let mut queue = pending_undos(state);
            let later = std::mem::take(&mut *queue);
            queue.push(pending);
            queue.extend(kept);
            queue.extend(later);
            return false;
        }
    }
    true
}

/// Writes one take-back as a commit.
async fn write_undo(state: &AppState, pending: &PendingUndo) -> Result<(), CheckpointError> {
    let undo = &pending.undo;
    if undo.tree_only() {
        return write_tree(
            state.checkpointer(),
            pending.author.clone(),
            pending.message.clone(),
            undo.records.clone(),
        )
        .await;
    }
    write_records(
        state.checkpointer(),
        pending.author.clone(),
        pending.message.clone(),
        undo.clone(),
    )
    .await
}

/// The take-backs not yet written.
fn pending_undos(state: &AppState) -> std::sync::MutexGuard<'_, Vec<PendingUndo>> {
    state
        .tree_undos()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reconciles the nodes `ids` from Git once. Returns whether every one is now in step.
pub(crate) async fn repair_ids(state: &AppState, ids: &[Uuid]) -> bool {
    let db = state.db();
    for id in ids {
        let id = *id;
        let store = Arc::clone(state.checkpointer());
        let record = tokio::task::spawn_blocking(move || store.read_tree_record(id)).await;
        let record = match record {
            Ok(Ok(Some(record))) => record,
            Ok(Ok(None)) => continue,
            Ok(Err(e)) => {
                eprintln!("sharecraft-server: could not read node {id} from Git: {e}");
                return false;
            }
            Err(e) => {
                eprintln!("sharecraft-server: could not read node {id} from Git: {e}");
                return false;
            }
        };
        let current = match db.node_rows().await {
            Ok(rows) => rows.into_iter().find(|row| row.id.0 == id),
            Err(e) => {
                eprintln!("sharecraft-server: could not repair node {id}: {e}");
                return false;
            }
        };
        if let Err(e) = repair(db, &record, current.as_ref()).await {
            eprintln!("sharecraft-server: could not repair node {id}: {e}");
            return false;
        }
    }
    true
}

/// Writes `record` into PostgreSQL if `current` differs from it, with the matching event marked
/// as a repair. Returns whether it wrote.
async fn repair(db: &Db, record: &TreeRecord, current: Option<&NodeRow>) -> Result<bool, String> {
    let row = to_row(record)?.normalized();
    let kind = match current {
        None => "node.created",
        Some(now) if same(now, &row) => {
            if row.kind == NodeKind::Document && row.purged_at.is_some() {
                db.delete_live_log(DocId(row.id.0))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            return Ok(false);
        }
        Some(now) if now.purged_at.is_none() && row.purged_at.is_some() => "node.purged",
        Some(now) if now.deleted_at.is_some() && row.deleted_at.is_none() => "node.created",
        Some(now) if now.deleted_at.is_none() && row.deleted_at.is_some() => "node.deleted",
        Some(now) if now.parent != row.parent || now.site != row.site => "node.moved",
        Some(now) if now.name != row.name => "node.renamed",
        Some(now) if row.bin_stage == Some(2) && now.bin_stage != Some(2) => "node.binned",
        Some(_) => "node.deleted",
    };
    let event = NewEvent {
        kind,
        actor: None,
        subject: None,
        document: document_of(row.kind, row.id),
        node: Some(row.id),
        detail: json!({
            "repaired": true,
            "name": row.name,
            "parent": row.parent.map(|p| p.0),
        }),
    };
    db.apply_node(&row, Some(event))
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// Whether PostgreSQL's row says what Git's does, recycle bin state included.
fn same(now: &NodeRow, git: &NodeRow) -> bool {
    let (now, git) = (now.normalized(), git.normalized());
    now.kind == git.kind
        && now.parent == git.parent
        && now.site == git.site
        && now.name == git.name
        && now.deleted_at.is_some() == git.deleted_at.is_some()
        && now.deleted_with == git.deleted_with
        && now.bin_stage == git.bin_stage
        && now.purged_at.is_some() == git.purged_at.is_some()
}

/// `records` ordered so each parent comes before its children, and the records that do not
/// lead up to a site (a missing parent, or a cycle).
fn parents_first(records: &[TreeRecord]) -> (Vec<&TreeRecord>, Vec<&TreeRecord>) {
    let mut children: HashMap<Option<Uuid>, Vec<&TreeRecord>> = HashMap::new();
    for record in records {
        children.entry(record.parent).or_default().push(record);
    }
    let mut ordered = Vec::with_capacity(records.len());
    let mut next = children.remove(&None).unwrap_or_default();
    while !next.is_empty() {
        let mut below = Vec::new();
        for record in next {
            ordered.push(record);
            below.extend(children.remove(&Some(record.id)).unwrap_or_default());
        }
        next = below;
    }
    let orphans = children.into_values().flatten().collect();
    (ordered, orphans)
}

async fn plan_create(
    state: &AppState,
    actor: &User,
    parent: Option<NodeId>,
    kind: NodeKind,
    name: &str,
    id: NodeId,
    library_kind: LibraryKind,
) -> Result<Option<Plan>, AccessError> {
    let db = state.db();
    let name = validate_node_name(name)?.to_owned();
    let author = author_of(actor);
    if kind == NodeKind::Site {
        if parent.is_some() {
            return Err(AccessError::WrongPlace);
        }
        let defaults = db.regional_defaults().await?;
        let shape = crate::templates::built_in_shape(crate::templates::TEAM, &defaults)
            .ok_or(AccessError::NotFound)?;
        return Ok(Some(
            plan_site(state, actor, id, &name, shape, NewSiteLook::default()).await?,
        ));
    }
    let parent = parent.ok_or(AccessError::WrongPlace)?;
    let (parent_node, access) = visible(db, actor, parent).await?;
    let (fits, needed) = match kind {
        NodeKind::Library => (parent_node.kind == NodeKind::Site, Perms::MANAGE_SITE),
        NodeKind::Folder => (
            matches!(parent_node.kind, NodeKind::Library | NodeKind::Folder),
            Perms::ADD,
        ),
        NodeKind::List => (false, Perms::MANAGE_SITE),
        NodeKind::Site | NodeKind::Document => (false, Perms::ADD),
    };
    if !fits {
        return Err(AccessError::WrongPlace);
    }
    require(&access, needed)?;
    // Only administrators make an asset library.
    let needs_admin = kind == NodeKind::Library && library_kind == LibraryKind::Asset;
    if needs_admin && !is_admin(db, actor).await? {
        return Err(AccessError::Forbidden);
    }
    if kind == NodeKind::Folder && folders_off(db, parent).await? {
        return Err(AccessError::FoldersOff);
    }
    if !db.name_free(parent, &name, None).await? {
        return Err(AccessError::NameTaken);
    }
    unused(state, id).await?;
    let parent_record = git_record(state, parent).await?;
    let record = new_record(
        id,
        kind,
        Some(parent),
        parent_record.site,
        &name,
        author.clone(),
    );
    let mut plan = Plan {
        id,
        message: format!("Create {} {name}", kind_word(kind)),
        undo: vec![deleted(&record, author)],
        events: vec![created_event(actor.id, &record)],
        records: vec![record],
        needs_admin,
        needs: vec![(parent, needed)],
        site_groups: false,
        document: None,
        ..Plan::default()
    };
    if kind == NodeKind::Library {
        // A new library's record goes into the same commit as its tree record.
        let library = LibraryRecord::new(
            id.0,
            LibraryFields {
                kind: library_kind.as_str().to_owned(),
                ..LibraryFields::default()
            },
        );
        plan.new_libraries = vec![library_settings_of(&library)?];
        plan.libraries = vec![library];
        plan.undo_removed_libraries = vec![id.0];
    }
    Ok(Some(plan))
}

/// The settings a library record holds, as PostgreSQL mirrors them.
fn library_settings_of(record: &LibraryRecord) -> Result<LibrarySettings, AccessError> {
    LibrarySettings::from_record(record).ok_or_else(|| {
        AccessError::Db(DbError::new(format!(
            "library {} has an unknown kind {:?}",
            record.id, record.kind
        )))
    })
}

/// Whether the library that `place` is in (or is) has its folders off.
async fn folders_off(db: &Db, place: NodeId) -> Result<bool, AccessError> {
    let Some(library) = db.library_of(place).await? else {
        return Ok(false);
    };
    Ok(db
        .library_settings(library)
        .await?
        .is_some_and(|settings| !settings.folders))
}

/// `FoldersOff` when the folder `id` would go into another library, one whose folders are off,
/// by moving into `destination`: a move of a folder within its own library is not refused, as
/// it adds no folder to the library.
async fn refuse_folder_into(db: &Db, id: NodeId, destination: NodeId) -> Result<(), AccessError> {
    let into = db.library_of(destination).await?;
    if into.is_some() && into != db.library_of(id).await? && folders_off(db, destination).await? {
        return Err(AccessError::FoldersOff);
    }
    Ok(())
}

/// Checks what moving `node` into `destination` brings into another library against the file
/// policies there: the file itself, or each live file below the folder, by name and by the
/// size of its current version. A move within one library brings nothing new into it and is
/// not checked.
async fn refuse_files_into(
    state: &AppState,
    node: &Node,
    destination: NodeId,
) -> Result<(), AccessError> {
    let db = state.db();
    let into = db.library_of(destination).await?;
    if into.is_none() || into == db.library_of(node.id).await? {
        return Ok(());
    }
    let Some((library, org)) = policies_at(db, destination).await? else {
        return Ok(());
    };
    let files: Vec<(DocId, String)> = match node.kind {
        NodeKind::Document => vec![(DocId(node.id.0), node.name.clone())],
        NodeKind::Folder => {
            let tree = read_tree(state.checkpointer()).await.map_err(git_failure)?;
            below(&tree, node.id.0)
                .into_iter()
                .filter(|r| r.deleted.is_none() && r.kind == kind_word(NodeKind::Document))
                .map(|r| (DocId(r.id), r.name.clone()))
                .collect()
        }
        NodeKind::Site | NodeKind::Library | NodeKind::List => Vec::new(),
    };
    for (_, name) in &files {
        check_name(name, &library, &org)?;
    }
    let docs: Vec<DocId> = files.iter().map(|(doc, _)| *doc).collect();
    for (_, size) in db.current_sizes(&docs).await? {
        check_size(size, &library)?;
    }
    Ok(())
}

/// Creates the library `id` named `name`, of the kind `kind`, in the site `site` for `actor`,
/// who needs `manage_site` on the site (an asset library also needs an enabled administrator):
/// its tree record and its library record, with the defaults for the kind, in one Git commit,
/// mirrored with `node.created` (see [`apply`]). Answers the library as PostgreSQL then holds
/// it.
///
/// # Errors
/// As [`apply`] for a library; `Forbidden` for an asset library made by anyone but an
/// administrator.
pub async fn create_library(
    state: &AppState,
    actor: &User,
    site: NodeId,
    id: NodeId,
    name: &str,
    kind: LibraryKind,
) -> Result<Applied, AccessError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    let db = state.db();
    let plan = plan_create(state, actor, Some(site), NodeKind::Library, name, id, kind).await?;
    if let Some(plan) = plan {
        let done = commit(state, Some(actor), plan).await?;
        erase_released(state, done).await;
    }
    let node = db.node(id).await?.ok_or(AccessError::NotFound)?;
    Ok(Applied {
        node,
        deleted: Vec::new(),
        renamed: None,
    })
}

/// Creates list node `id` named `name` directly in `site`, using the organisation content type
/// or same-site content type `content_type`. The actor needs `manage_site` on the site. Its tree
/// record is written on `main`, its settings on its own list ref, and its node and list rows in
/// one re-judged PostgreSQL transaction before its physical structure is applied. Once those are
/// committed it succeeds: its generated tables are tried until they can store items, and if they
/// still cannot (or only its indexes wait) the list stays pending for the retry sweep.
///
/// # Errors
/// Returns `InvalidStructure` for an absent or other-site content type, or the access, Git,
/// structure, or database error from creating the list, all before anything is committed.
pub async fn create_list(
    state: &AppState,
    actor: &User,
    site: NodeId,
    id: NodeId,
    name: &str,
    content_type: Uuid,
    description: &str,
) -> Result<Applied, crate::lists::ListError> {
    use revisions::Level;

    let turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    validate_description(description)?;
    let mut plan = plan_create_list(state, actor, site, name, id).await?;
    let resolved = crate::lists::schema::resolved(state, content_type).await?;
    let content_type_record = crate::lists::schema::type_record(state, content_type).await?;
    let type_visible = match content_type_record.level {
        Level::Org => true,
        Level::Site(type_site) => type_site == site.0,
    };
    if !type_visible {
        return Err(crate::lists::StructureError::UnknownType(content_type).into());
    }
    let author = author_of(actor);
    plan.new_lists.push(ListRecord {
        schema: 1,
        id: id.0,
        site: site.0,
        content_type: resolved.id,
        database: "main".to_owned(),
        description: description.to_owned(),
        created: Stamp {
            at: now_text(),
            by: author,
        },
        views: Vec::new(),
        default_view: None,
        views_version: 0,
    });
    let committed_node = plan
        .records
        .iter()
        .find(|record| record.id == id.0)
        .ok_or_else(|| DbError::new("new list plan has no tree record"))
        .and_then(node_from_created_record)?;
    let done = commit(state, Some(actor), plan).await?;
    erase_released(state, done).await;
    // The list is committed: its structure runs are serialised by the list's own advisory lock
    // and generation counter, so the tree need not wait for them.
    drop(turn);
    // A committed create always succeeds. Tables that cannot be made yet leave the list pending
    // for the sweep, and the answer says so.
    if let Err(error) = crate::lists::tables::apply_new_list(state, id.0).await {
        eprintln!(
            "sharecraft-server: new list {} structure could not be applied yet: {error}",
            id.0
        );
        if let Err(mark_error) = state.db().mark_list_structure_pending(id.0).await {
            eprintln!(
                "sharecraft-server: new list {} could not be marked pending: {mark_error}",
                id.0
            );
        }
    }
    let node = created_list_answer(state.db().node(id).await, committed_node, id);
    Ok(Applied {
        node,
        deleted: Vec::new(),
        renamed: None,
    })
}

fn created_list_answer(read: Result<Option<Node>, DbError>, committed: Node, id: NodeId) -> Node {
    match read {
        Ok(Some(node)) => node,
        Ok(None) => {
            eprintln!(
                "sharecraft-server: committed list {} was absent from its answer read",
                id.0
            );
            committed
        }
        Err(error) => {
            eprintln!(
                "sharecraft-server: committed list {} answer read failed: {error}",
                id.0
            );
            committed
        }
    }
}

fn node_from_created_record(record: &TreeRecord) -> Result<Node, DbError> {
    let row = to_row(record).map_err(DbError::new)?;
    Ok(Node {
        id: row.id,
        kind: row.kind,
        parent: row.parent,
        site: row.site,
        name: row.name,
        unique_scope: row.kind == NodeKind::Site,
        deleted: row.deleted_at.is_some(),
        created_by: row.created_by,
        created_at: row.created_at,
    })
}

async fn plan_create_list(
    state: &AppState,
    actor: &User,
    site: NodeId,
    name: &str,
    id: NodeId,
) -> Result<Plan, AccessError> {
    let db = state.db();
    let name = validate_node_name(name)?.to_owned();
    let (parent, access) = visible(db, actor, site).await?;
    if parent.kind != NodeKind::Site {
        return Err(AccessError::WrongPlace);
    }
    require(&access, Perms::MANAGE_SITE)?;
    if !db.name_free(site, &name, None).await? {
        return Err(AccessError::NameTaken);
    }
    unused(state, id).await?;
    let parent_record = git_record(state, site).await?;
    let author = author_of(actor);
    let record = new_record(
        id,
        NodeKind::List,
        Some(site),
        parent_record.site,
        &name,
        author.clone(),
    );
    Ok(Plan {
        id,
        message: format!("Create list {name}"),
        undo: vec![deleted(&record, author)],
        events: vec![created_event(actor.id, &record)],
        records: vec![record],
        needs: vec![(site, Perms::MANAGE_SITE)],
        ..Plan::default()
    })
}

/// Creates the site `id` named `name` for `actor`, an administrator, with the libraries (each
/// of its kind, with its settings), folders, settings and navigation of `shape`: the site, its
/// libraries and folders, its site record and its libraries' records in one Git commit, then mirrored into PostgreSQL in one transaction with its
/// three groups (empty but for the creator, who joins Owners) and a `node.created` event for
/// each node. The navigation's library names become the new libraries (an item naming a
/// library the shape does not hold is left out, with its children) and its audiences the new
/// site's groups of those purposes. The shape's look is written in the same commit, its images
/// and fonts resolved from the brand centre and pinned to the site (see
/// [`crate::looks::template_site_look`]; references it cannot fill are left out and answered),
/// held to the brand policy when the creator is not an administrator. Answers the site as
/// PostgreSQL then holds it, and the references left out.
///
/// # Errors
/// `Forbidden` unless `actor` is an enabled administrator; `InvalidName`, `NameTaken`;
/// `InvalidSetting` for a description over 500 characters, `InvalidLanguage`,
/// `InvalidTimeZone`; `InvalidTemplate` for a shape that breaks a template's rules; `Exists`
/// for an id already used; `OutOfStep` while the tree needs repair; the look's refusals
/// (`low_contrast`, `invalid_look`, `not_allowed`); otherwise the Git or database error.
pub(crate) async fn create_site(
    state: &AppState,
    actor: &User,
    id: NodeId,
    name: &str,
    shape: SiteShape,
) -> Result<(Applied, Vec<crate::templates::Unresolved>), BrandError> {
    let _turn = state.tree_lock().lock().await;
    ensure_in_step(state).await?;
    if !is_admin(state.db(), actor).await? {
        return Err(AccessError::Forbidden.into());
    }
    let look = match &shape.look {
        Some(template) => {
            let name = validate_node_name(name)?;
            crate::looks::template_site_look(state, actor, template, name).await?
        }
        None => NewSiteLook::default(),
    };
    let unresolved = look.unresolved.clone();
    let plan = plan_site(state, actor, id, name, shape, look).await?;
    let done = commit(state, Some(actor), plan).await?;
    erase_released(state, done).await;
    let node = state.db().node(id).await?.ok_or(AccessError::NotFound)?;
    Ok((
        Applied {
            node,
            deleted: Vec::new(),
            renamed: None,
        },
        unresolved,
    ))
}

/// Works out a new site from `shape`, with the look `look` (see [`create_site`]).
async fn plan_site(
    state: &AppState,
    actor: &User,
    id: NodeId,
    name: &str,
    shape: SiteShape,
    look: NewSiteLook,
) -> Result<Plan, AccessError> {
    let db = state.db();
    let name = validate_node_name(name)?.to_owned();
    let current = db.user(actor.id).await?;
    if !current.is_some_and(|u| u.is_admin && !u.disabled) {
        return Err(AccessError::Forbidden);
    }
    validate_description(&shape.description)?;
    validate_language(&shape.language)?;
    validate_time_zone(&shape.time_zone)?;
    validate_template_body(&shape.body())?;
    if !db.site_name_free(&name, None).await? {
        return Err(AccessError::NameTaken);
    }
    unused(state, id).await?;
    let author = author_of(actor);
    let mut records = vec![new_record(
        id,
        NodeKind::Site,
        None,
        id.0,
        &name,
        author.clone(),
    )];
    let mut libraries = HashMap::new();
    let mut library_records = Vec::new();
    for library in &shape.libraries {
        let library_id = NodeId(Uuid::new_v4());
        libraries.insert(library.name.to_lowercase(), library_id.0);
        library_records.push(LibraryRecord::new(library_id.0, library.settings.clone()));
        records.push(new_record(
            library_id,
            NodeKind::Library,
            Some(id),
            id.0,
            &library.name,
            author.clone(),
        ));
        let mut next: Vec<(NodeId, &[TemplateFolder])> = vec![(library_id, &library.folders)];
        while let Some((parent, folders)) = next.pop() {
            for folder in folders {
                let folder_id = NodeId(Uuid::new_v4());
                records.push(new_record(
                    folder_id,
                    NodeKind::Folder,
                    Some(parent),
                    id.0,
                    &folder.name,
                    author.clone(),
                ));
                next.push((folder_id, &folder.folders));
            }
        }
    }
    let group_ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    let navigation = shape
        .navigation
        .as_ref()
        .map(|items| crate::templates::resolve_navigation(items, &libraries, group_ids));
    let site_record = SiteRecord {
        schema: SITE_SCHEMA,
        id: id.0,
        kind: shape.kind.as_str().to_owned(),
        description: shape.description.clone(),
        language: shape.language.clone(),
        time_zone: shape.time_zone.clone(),
        template: Some(shape.template.clone()),
        archived: None,
        hub: None,
        joined_hub: None,
        navigation,
        look: look.look,
        themes: Vec::new(),
        font_packages: look.font_packages,
    };
    let undo = records.iter().map(|r| deleted(r, author.clone())).collect();
    let events = records.iter().map(|r| created_event(actor.id, r)).collect();
    Ok(Plan {
        id,
        message: format!("Create site {name}"),
        records,
        undo,
        new_sites: vec![crate::sites::settings_of(&site_record).map_err(DbError::new)?],
        sites: vec![site_record],
        undo_removed_sites: vec![id.0],
        new_libraries: library_records
            .iter()
            .map(library_settings_of)
            .collect::<Result<_, _>>()?,
        undo_removed_libraries: library_records.iter().map(|r| r.id).collect(),
        libraries: library_records,
        site_group_ids: Some(group_ids),
        needs_admin: true,
        needs: Vec::new(),
        site_groups: true,
        document: None,
        events,
        ..Plan::default()
    })
}

async fn plan_rename(
    state: &AppState,
    actor: &User,
    id: NodeId,
    name: &str,
) -> Result<Option<Plan>, AccessError> {
    let db = state.db();
    let (node, access) = visible(db, actor, id).await?;
    let needed = match node.kind {
        NodeKind::Site | NodeKind::Library | NodeKind::List => Perms::MANAGE_SITE,
        NodeKind::Folder | NodeKind::Document => Perms::EDIT,
    };
    require(&access, needed)?;
    let name = match db.document(DocId(id.0)).await? {
        Some(document) if node.kind == NodeKind::Document => {
            validate_document_name(name, document.editor)?
        }
        _ => validate_node_name(name)?,
    }
    .to_owned();
    let before = git_record(state, id).await?;
    if before.name == name {
        return Ok(None);
    }
    // A file's new name is checked against the policies where it is.
    if node.kind == NodeKind::Document {
        check_policies(db, id, &name, None).await?;
    }
    let free = match node.parent {
        None => db.site_name_free(&name, Some(id)).await?,
        Some(parent) => db.name_free(parent, &name, Some(id)).await?,
    };
    if !free {
        return Err(AccessError::NameTaken);
    }
    let mut after = before.clone();
    after.name.clone_from(&name);
    Ok(Some(Plan {
        id,
        message: format!("Rename {} {} to {name}", kind_word(node.kind), before.name),
        events: vec![NewEvent {
            kind: "node.renamed",
            actor: Some(actor.id),
            subject: None,
            document: document_of(node.kind, id),
            node: Some(id),
            detail: json!({ "from": before.name, "to": name }),
        }],
        records: vec![after],
        undo: vec![before],
        needs_admin: false,
        needs: vec![(id, needed)],
        site_groups: false,
        document: None,
        ..Plan::default()
    }))
}

async fn plan_move(
    state: &AppState,
    actor: &User,
    id: NodeId,
    destination: NodeId,
) -> Result<Option<Plan>, AccessError> {
    let db = state.db();
    let (node, access) = visible(db, actor, id).await?;
    if !matches!(node.kind, NodeKind::Folder | NodeKind::Document) {
        return Err(AccessError::WrongPlace);
    }
    let (place, place_access) = visible(db, actor, destination).await?;
    if !matches!(place.kind, NodeKind::Library | NodeKind::Folder) {
        return Err(AccessError::WrongPlace);
    }
    require(&access, Perms::EDIT)?;
    require(&place_access, Perms::ADD)?;
    if db.is_at_or_below(destination, id).await? {
        return Err(AccessError::IntoItself);
    }
    if node.parent == Some(destination) {
        return Ok(None);
    }
    if node.kind == NodeKind::Folder {
        refuse_folder_into(db, id, destination).await?;
    }
    refuse_files_into(state, &node, destination).await?;
    if !db.name_free(destination, &node.name, Some(id)).await? {
        return Err(AccessError::NameTaken);
    }
    let before = git_record(state, id).await?;
    let place_record = git_record(state, destination).await?;
    let mut after = before.clone();
    after.parent = Some(destination.0);
    after.site = place_record.site;
    let mut records = vec![after];
    let mut undo = vec![before.clone()];
    if place_record.site != before.site {
        // Everything below moves to the new site too.
        let tree = read_tree(state.checkpointer()).await.map_err(git_failure)?;
        for below in below(&tree, id.0) {
            let mut moved = below.clone();
            moved.site = place_record.site;
            undo.push(below.clone());
            records.push(moved);
        }
    }
    Ok(Some(Plan {
        id,
        message: format!(
            "Move {} {} to {}",
            kind_word(node.kind),
            node.name,
            place.name
        ),
        events: vec![NewEvent {
            kind: "node.moved",
            actor: Some(actor.id),
            subject: None,
            document: document_of(node.kind, id),
            node: Some(id),
            detail: json!({ "from": before.parent, "to": destination.0 }),
        }],
        records,
        undo,
        needs_admin: false,
        needs: vec![(destination, Perms::ADD), (id, Perms::EDIT)],
        site_groups: false,
        document: None,
        ..Plan::default()
    }))
}

/// Deletes `id`, and for a folder or library every live item below it, to the first stage of
/// the site's recycle bin: each record marked deleted now by `actor` and with `id`, `id` the
/// entry. Items below that were deleted before keep their own entries. A file needs `delete` on
/// itself; a folder `delete` on itself and on every live place below it with permissions of
/// its own (`ForbiddenBelow` otherwise); a library `manage_site` on its site and `delete` on
/// itself, when it has permissions of its own, and on every live place below it with
/// permissions of its own (`ForbiddenBelow` otherwise). A list needs `manage_site` on its site.
async fn plan_delete(state: &AppState, actor: &User, id: NodeId) -> Result<Plan, AccessError> {
    let db = state.db();
    let (node, access) = visible(db, actor, id).await?;
    let mut needs = Vec::new();
    let mut below_from: Vec<NodeId> = Vec::new();
    match node.kind {
        // Administrators delete whole sites; for anyone else a site cannot be deleted.
        NodeKind::Site if is_admin(db, actor).await? => {
            return plan_delete_site(state, actor, &node).await;
        }
        NodeKind::Site => return Err(AccessError::IsSite),
        NodeKind::Library => {
            let site_access = db
                .effective_access(actor.id, node.site)
                .await?
                .ok_or(AccessError::NotFound)?;
            require(&site_access, Perms::MANAGE_SITE)?;
            needs.push((node.site, Perms::MANAGE_SITE));
            // The library itself, when it has permissions of its own, is one of the places
            // inside the site that the deletion takes.
            if node.unique_scope {
                below_from.push(id);
            }
        }
        NodeKind::List => {
            let site_access = db
                .effective_access(actor.id, node.site)
                .await?
                .ok_or(AccessError::NotFound)?;
            require(&site_access, Perms::MANAGE_SITE)?;
            needs.push((node.site, Perms::MANAGE_SITE));
        }
        NodeKind::Folder | NodeKind::Document => {
            require(&access, Perms::DELETE)?;
            needs.push((id, Perms::DELETE));
        }
    }
    if matches!(node.kind, NodeKind::Folder | NodeKind::Library) {
        below_from.extend(db.scopes_below(id).await?);
    }
    let needs_below = below_from.len();
    for scope in below_from {
        let access = db.effective_access(actor.id, scope).await?;
        if !access
            .as_ref()
            .is_some_and(|a| a.perms.contains(Perms::DELETE))
        {
            return Err(match access {
                Some(access) if access.archived() => AccessError::Archived,
                _ => AccessError::ForbiddenBelow,
            });
        }
        needs.push((scope, Perms::DELETE));
    }
    let before = git_record(state, id).await?;
    let mut undo = vec![before.clone()];
    if matches!(node.kind, NodeKind::Folder | NodeKind::Library) {
        let tree = read_tree(state.checkpointer()).await.map_err(git_failure)?;
        undo.extend(
            below(&tree, id.0)
                .into_iter()
                .filter(|r| r.deleted.is_none())
                .cloned(),
        );
    }
    let stamp = Stamp {
        at: now_text(),
        by: author_of(actor),
    };
    let records: Vec<TreeRecord> = undo
        .iter()
        .map(|r| {
            let mut gone = r.clone();
            gone.deleted = Some(stamp.clone());
            gone.deleted_with = Some(id.0);
            gone.bin_stage = (r.id == id.0).then_some(1);
            gone
        })
        .collect();
    let documents: Vec<DocId> = records
        .iter()
        .filter(|r| r.kind == kind_word(NodeKind::Document))
        .map(|r| DocId(r.id))
        .collect();
    let mut events = vec![NewEvent {
        kind: "node.deleted",
        actor: Some(actor.id),
        subject: None,
        document: document_of(node.kind, id),
        node: Some(id),
        detail: json!({ "name": node.name, "items": records.len() }),
    }];
    // Each file deleted with a folder has the deletion in its own history too.
    events.extend(
        records
            .iter()
            .filter(|r| r.id != id.0 && r.kind == kind_word(NodeKind::Document))
            .map(|r| NewEvent {
                kind: "node.deleted",
                actor: Some(actor.id),
                subject: None,
                document: Some(DocId(r.id)),
                node: Some(NodeId(r.id)),
                detail: json!({ "name": r.name, "with": id.0 }),
            }),
    );
    Ok(Plan {
        id,
        message: format!("Delete {} {}", kind_word(node.kind), node.name),
        events,
        records,
        undo,
        needs,
        needs_below,
        deleted: documents,
        ..Plan::default()
    })
}

/// Deletes the site `node` for `actor`, an administrator: its site record in Git marked deleted
/// by `actor`, with no bin stage, and nothing else; everything in it is then unreachable by the
/// rule that a deleted node at or above means no access. Its links stay unrevoked and its
/// requests open, so a restore gives everything back. Recorded as `site.deleted`.
async fn plan_delete_site(
    state: &AppState,
    actor: &User,
    node: &Node,
) -> Result<Plan, AccessError> {
    let before = git_record(state, node.id).await?;
    let mut after = before.clone();
    after.deleted = Some(Stamp {
        at: now_text(),
        by: author_of(actor),
    });
    after.deleted_with = Some(node.id.0);
    after.bin_stage = None;
    Ok(Plan {
        id: node.id,
        message: format!("Delete site {}", node.name),
        records: vec![after],
        undo: vec![before],
        needs_admin: true,
        events: vec![NewEvent {
            kind: "site.deleted",
            actor: Some(actor.id),
            subject: None,
            document: None,
            node: Some(node.id),
            detail: json!({ "name": node.name }),
        }],
        ..Plan::default()
    })
}

/// Whether `actor` is, as the records now hold, an enabled administrator.
async fn is_admin(db: &Db, actor: &User) -> Result<bool, AccessError> {
    Ok(db
        .user(actor.id)
        .await?
        .is_some_and(|user| user.is_admin && !user.disabled))
}

/// The deletion a record belongs to: the entry it was deleted with (its own id for a record
/// deleted before the recycle bin); `None` for a live record.
fn deleted_with(record: &TreeRecord) -> Option<Uuid> {
    record
        .deleted
        .as_ref()
        .map(|_| record.deleted_with.unwrap_or(record.id))
}

/// The bin stage of the entry `record`; a record from before the bin is in the first.
fn stage_of(record: &TreeRecord) -> BinStage {
    match record.bin_stage {
        Some(2) => BinStage::Second,
        _ => BinStage::First,
    }
}

/// The recycle bin entry `id` as Git records it, if `id` is one: deleted, not purged, and the
/// item its deletion started from.
async fn bin_record(state: &AppState, id: NodeId) -> Result<TreeRecord, AccessError> {
    let record = git_record(state, id).await?;
    // A deleted site is in no bin: it is restored and purged as a whole.
    if record.purged.is_some()
        || deleted_with(&record) != Some(id.0)
        || record.kind == kind_word(NodeKind::Site)
    {
        return Err(AccessError::NotFound);
    }
    Ok(record)
}

/// What a person needs to restore or move on the entry `record` (or a folder deleted with it,
/// `node`), which they must be able to see: in the first stage `delete` on `node` as if it were
/// live, in the second `manage_site` on the site. Checked now (`NotFound` if they cannot see
/// it, `Forbidden` if they can and lack the permission); returned to be judged again when the
/// change is applied.
async fn bin_need(
    db: &Db,
    actor: &User,
    record: &TreeRecord,
    node: NodeId,
) -> Result<(NodeId, Perms), AccessError> {
    match stage_of(record) {
        BinStage::First => {
            let access = db
                .access_as_if_live(actor.id, node)
                .await?
                .ok_or(AccessError::NotFound)?;
            require(&access, Perms::DELETE)?;
            Ok((node, Perms::DELETE))
        }
        BinStage::Second => {
            let site = NodeId(record.site);
            match db.effective_access(actor.id, site).await? {
                Some(access) if access.perms.contains(Perms::MANAGE_SITE) => {
                    Ok((site, Perms::MANAGE_SITE))
                }
                // Its managers see the entry still, and are told why nothing changes.
                Some(access)
                    if access.archived()
                        && access.ignoring_archive().contains(Perms::MANAGE_SITE) =>
                {
                    Err(AccessError::Archived)
                }
                _ => Err(AccessError::NotFound),
            }
        }
    }
}

/// `record` live again: no longer deleted, in no bin.
fn revived(record: &TreeRecord) -> TreeRecord {
    let mut back = record.clone();
    back.deleted = None;
    back.deleted_with = None;
    back.bin_stage = None;
    back.purged = None;
    back
}

/// Restores the entry `id` and everything deleted with it (see [`apply`]).
async fn plan_restore(state: &AppState, actor: &User, id: NodeId) -> Result<Plan, AccessError> {
    let db = state.db();
    let entry = bin_record(state, id).await?;
    let mut needs = vec![bin_need(db, actor, &entry, id).await?];
    let tree = read_tree(state.checkpointer()).await.map_err(git_failure)?;
    let by_id: HashMap<Uuid, &TreeRecord> = tree.iter().map(|r| (r.id, r)).collect();
    let mut group = vec![&entry];
    group.extend(
        below(&tree, id.0)
            .into_iter()
            .filter(|r| r.purged.is_none() && deleted_with(r) == Some(id.0)),
    );

    // The folders above it still in the bin, nearest first, up to the first live one; none
    // if a folder above it was purged, when it goes to the top of its library.
    let mut alone: Vec<&TreeRecord> = Vec::new();
    let mut purged_above = false;
    let mut next = entry.parent;
    while let Some(parent) = next {
        let record = by_id
            .get(&parent)
            .copied()
            .ok_or_else(|| git_failure(missing(parent)))?;
        if record.purged.is_some() {
            purged_above = true;
            break;
        }
        if record.deleted.is_none() {
            break;
        }
        alone.push(record);
        next = record.parent;
    }
    let mut new_parent = entry.parent;
    if purged_above {
        alone.clear();
        let mut up = entry.parent;
        new_parent = None;
        while let Some(at) = up {
            let record = by_id
                .get(&at)
                .copied()
                .ok_or_else(|| git_failure(missing(at)))?;
            if record.kind == kind_word(NodeKind::Library) {
                new_parent = Some(record.id);
                break;
            }
            up = record.parent;
        }
        if new_parent.is_none() {
            return Err(git_failure(missing(id.0)));
        }
    }
    for folder in &alone {
        let top = deleted_with(folder)
            .and_then(|with| by_id.get(&with).copied())
            .unwrap_or(folder);
        let need = bin_need(db, actor, top, NodeId(folder.id))
            .await
            .map_err(|e| match e {
                AccessError::NotFound | AccessError::Forbidden => AccessError::ParentInBin,
                other => other,
            })?;
        needs.push(need);
    }
    // Ancestors before descendants, each once.
    needs.reverse();
    let mut seen = HashSet::new();
    needs.retain(|(node, _)| seen.insert(*node));

    // What was deleted with a folder restored alone stays in the bin: each part of it whose
    // folder is live again becomes an entry of its own, in its entry's stage.
    let alone_ids: HashSet<Uuid> = alone.iter().map(|r| r.id).collect();
    let mut retopped = Vec::new();
    for folder in &alone {
        if deleted_with(folder) != Some(folder.id) {
            continue;
        }
        let stage = folder.bin_stage.unwrap_or(1);
        let left: Vec<&TreeRecord> = below(&tree, folder.id)
            .into_iter()
            .filter(|r| {
                r.purged.is_none()
                    && deleted_with(r) == Some(folder.id)
                    && !alone_ids.contains(&r.id)
            })
            .collect();
        let left_ids: HashSet<Uuid> = left.iter().map(|r| r.id).collect();
        for record in left {
            let mut top = record;
            while let Some(parent) = top.parent.filter(|p| left_ids.contains(p)) {
                match by_id.get(&parent) {
                    Some(above) => top = above,
                    None => break,
                }
            }
            let mut moved = record.clone();
            moved.deleted_with = Some(top.id);
            moved.bin_stage = (top.id == record.id).then_some(stage);
            retopped.push((record, moved));
        }
    }

    // The highest node restored is the one whose name may be taken now.
    let mut restored: Vec<TreeRecord> = alone.iter().rev().map(|r| revived(r)).collect();
    restored.extend(group.iter().map(|r| revived(r)));
    if let Some(first) = restored.first_mut() {
        if first.id == id.0 {
            first.parent = new_parent;
        }
        let parent = first.parent.map(NodeId).ok_or(AccessError::WrongPlace)?;
        let taken: HashSet<String> = db.live_child_names(parent).await?.into_iter().collect();
        if taken.contains(&first.name.to_lowercase()) {
            let editor = if first.kind == kind_word(NodeKind::Document) {
                db.document(DocId(first.id)).await?.map(|d| d.editor)
            } else {
                None
            };
            first.name = unique_node_name(&first.name, editor, &taken);
        }
    }
    let renamed = restored.first().and_then(|first| {
        let before = by_id.get(&first.id)?;
        (before.name != first.name).then(|| (NodeId(first.id), before.name.clone()))
    });

    let mut undo: Vec<TreeRecord> = alone.iter().rev().map(|r| (*r).clone()).collect();
    undo.extend(group.iter().map(|r| (*r).clone()));
    let mut events: Vec<NewEvent> = alone
        .iter()
        .rev()
        .map(|folder| NewEvent {
            kind: "node.restored",
            actor: Some(actor.id),
            subject: None,
            document: None,
            node: Some(NodeId(folder.id)),
            detail: json!({ "name": folder.name, "alone": true, "for": id.0 }),
        })
        .collect();
    let kind = parse_kind(&entry.kind).unwrap_or(NodeKind::Folder);
    let restored_entry = restored.iter().find(|r| r.id == id.0);
    events.push(NewEvent {
        kind: "node.restored",
        actor: Some(actor.id),
        subject: None,
        document: document_of(kind, id),
        node: Some(id),
        detail: json!({
            "name": restored_entry.map_or(&entry.name, |r| &r.name),
            "from_name": renamed.as_ref().map(|(_, from)| from),
            "parent": restored_entry.and_then(|r| r.parent),
            "items": group.len(),
            "folders_restored": alone.len(),
        }),
    });
    for (before, after) in retopped {
        undo.push(before.clone());
        restored.push(after);
    }
    Ok(Plan {
        id,
        message: format!("Restore {} {}", kind_word(kind), entry.name),
        records: restored,
        undo,
        needs,
        events,
        as_if_live: true,
        renamed,
        ..Plan::default()
    })
}

/// Moves the entry `id` from the first stage of the bin to the second.
async fn plan_to_second_stage(
    state: &AppState,
    actor: &User,
    id: NodeId,
) -> Result<Plan, AccessError> {
    let entry = bin_record(state, id).await?;
    let need = bin_need(state.db(), actor, &entry, id).await?;
    if stage_of(&entry) != BinStage::First {
        return Err(AccessError::WrongPlace);
    }
    let mut after = entry.clone();
    after.bin_stage = Some(2);
    let kind = parse_kind(&entry.kind).unwrap_or(NodeKind::Folder);
    Ok(Plan {
        id,
        message: format!(
            "Move {} {} to the second stage of the recycle bin",
            kind_word(kind),
            entry.name
        ),
        events: vec![NewEvent {
            kind: "node.binned",
            actor: Some(actor.id),
            subject: None,
            document: document_of(kind, id),
            node: Some(id),
            detail: json!({ "name": entry.name }),
        }],
        records: vec![after],
        undo: vec![entry],
        needs: vec![need],
        as_if_live: true,
        ..Plan::default()
    })
}

/// Purges the entry `id` with everything deleted with it: by `actor` from the second stage
/// (with `manage_site` on the site), or by the server (`None`) at any stage when its time in
/// the bin is up. Items below it deleted on their own keep their entries, except below a
/// library: with no library left to restore them into, they are purged with it.
async fn plan_purge(
    state: &AppState,
    actor: Option<&User>,
    id: NodeId,
) -> Result<Plan, AccessError> {
    let entry = bin_record(state, id).await?;
    let needs = match actor {
        Some(actor) => {
            let need = bin_need(state.db(), actor, &entry, id).await?;
            if stage_of(&entry) != BinStage::Second {
                return Err(AccessError::WrongPlace);
            }
            vec![need]
        }
        None => Vec::new(),
    };
    let tree = read_tree(state.checkpointer()).await.map_err(git_failure)?;
    let library = entry.kind == kind_word(NodeKind::Library);
    let mut undo = vec![entry.clone()];
    undo.extend(
        below(&tree, id.0)
            .into_iter()
            .filter(|r| r.purged.is_none() && (library || deleted_with(r) == Some(id.0)))
            .cloned(),
    );
    let stamp = Stamp {
        at: now_text(),
        by: actor.map_or_else(server_author, author_of),
    };
    let records: Vec<TreeRecord> = undo
        .iter()
        .map(|r| {
            let mut gone = r.clone();
            gone.purged = Some(stamp.clone());
            gone.bin_stage = None;
            gone
        })
        .collect();
    let kind = parse_kind(&entry.kind).unwrap_or(NodeKind::Folder);
    Ok(Plan {
        id,
        message: format!("Purge {} {}", kind_word(kind), entry.name),
        events: vec![NewEvent {
            kind: "node.purged",
            actor: actor.map(|a| a.id),
            subject: None,
            document: document_of(kind, id),
            node: Some(id),
            detail: json!({ "name": entry.name, "items": records.len() }),
        }],
        records,
        undo,
        needs,
        as_if_live: true,
        ..Plan::default()
    })
}

/// Copies `id` into `destination` for `actor` (see [`apply`]): the new records, their files,
/// the `node.copied` events naming the sources, and the latest version of each file, its
/// content held (an old inline version written to the store first) and then claimed. For a
/// copy from a template (`template`), content still pending at the malware scanner is refused
/// too (`Held(Pending)`), even when an editor saved it and it is available elsewhere.
async fn plan_copy(
    state: &AppState,
    actor: &User,
    id: NodeId,
    destination: NodeId,
    name: Option<&str>,
    template: bool,
) -> Result<Plan, AccessError> {
    let db = state.db();
    let (node, access) = visible(db, actor, id).await?;
    if !matches!(node.kind, NodeKind::Folder | NodeKind::Document) {
        return Err(AccessError::WrongPlace);
    }
    let (place, place_access) = visible(db, actor, destination).await?;
    if !matches!(place.kind, NodeKind::Library | NodeKind::Folder) {
        return Err(AccessError::WrongPlace);
    }
    require(&access, Perms::VIEW)?;
    require(&place_access, Perms::ADD)?;
    if db.is_at_or_below(destination, id).await? {
        return Err(AccessError::IntoItself);
    }
    // A copy of a folder makes new folders, wherever it comes from.
    if node.kind == NodeKind::Folder && folders_off(db, destination).await? {
        return Err(AccessError::FoldersOff);
    }
    let tree = read_tree(state.checkpointer()).await.map_err(git_failure)?;
    let source = tree
        .iter()
        .find(|r| r.id == id.0 && r.deleted.is_none())
        .ok_or(AccessError::NotFound)?;
    let place_record = git_record(state, destination).await?;

    // The source, and every live item below it the person may view whose folder is copied.
    // Each with the id of its copy.
    let new_top = NodeId(Uuid::new_v4());
    let mut chosen: Vec<(&TreeRecord, Uuid)> = vec![(source, new_top.0)];
    let mut ids: HashMap<Uuid, Uuid> = HashMap::from([(source.id, new_top.0)]);
    for record in below(&tree, id.0) {
        if record.deleted.is_some() || !record.parent.is_some_and(|p| ids.contains_key(&p)) {
            continue;
        }
        let viewable = db
            .effective_access(actor.id, NodeId(record.id))
            .await?
            .is_some_and(|a| a.perms.contains(Perms::VIEW));
        if viewable {
            let fresh = Uuid::new_v4();
            ids.insert(record.id, fresh);
            chosen.push((record, fresh));
        }
    }
    let mut editors: HashMap<Uuid, Editor> = HashMap::new();
    for (record, _) in &chosen {
        if record.kind == kind_word(NodeKind::Document)
            && let Some(document) = db.document(DocId(record.id)).await?
        {
            editors.insert(record.id, document.editor);
        }
    }
    // A file Git holds with no document row cannot be opened, so it is not copied.
    chosen.retain(|(r, _)| r.kind != kind_word(NodeKind::Document) || editors.contains_key(&r.id));

    // The top item's name: as asked, or as it is, cleaned and made unique where it goes.
    let editor = editors.get(&source.id).copied();
    if node.kind == NodeKind::Document && editor.is_none() {
        return Err(AccessError::NotFound);
    }
    let asked = name.unwrap_or(&source.name).trim().to_owned();
    let cleaned = match editor {
        Some(editor) => {
            let cleaned = clean_name(&asked, editor);
            validate_document_name(&cleaned, editor)?;
            cleaned
        }
        None => clean_folder_name(&asked),
    };
    let taken: HashSet<String> = db
        .live_child_names(destination)
        .await?
        .into_iter()
        .collect();
    let top_name = unique_node_name(&cleaned, editor, &taken);
    let renamed = (top_name != asked).then(|| (new_top, asked.clone()));

    // Every file the copy makes is a new file where it goes: the policies there hold for each.
    let policies = policies_at(db, destination).await?;
    if let Some((library, org)) = &policies {
        for (record, _) in chosen.iter().filter(|(r, _)| editors.contains_key(&r.id)) {
            let name = if record.id == source.id {
                top_name.as_str()
            } else {
                record.name.as_str()
            };
            check_name(name, library, org)?;
        }
    }

    let author = author_of(actor);
    let mut records = Vec::with_capacity(chosen.len());
    for (record, fresh) in &chosen {
        let kind = parse_kind(&record.kind).unwrap_or(NodeKind::Folder);
        let (parent, name) = if record.id == source.id {
            (destination, top_name.as_str())
        } else {
            let parent = record.parent.and_then(|p| ids.get(&p)).copied();
            (
                NodeId(parent.ok_or_else(|| git_failure(missing(record.id)))?),
                record.name.as_str(),
            )
        };
        records.push(new_record(
            NodeId(*fresh),
            kind,
            Some(parent),
            place_record.site,
            name,
            author.clone(),
        ));
    }
    let copies: Vec<(NodeId, Editor)> = chosen
        .iter()
        .filter_map(|(r, fresh)| editors.get(&r.id).map(|e| (NodeId(*fresh), *e)))
        .collect();

    let mut events = vec![NewEvent {
        kind: "node.copied",
        actor: Some(actor.id),
        subject: None,
        document: document_of(node.kind, new_top),
        node: Some(new_top),
        detail: json!({
            "from": source.id,
            "name": top_name,
            "parent": destination.0,
            "items": records.len(),
        }),
    }];
    events.extend(
        chosen
            .iter()
            .filter(|(r, _)| r.id != source.id && editors.contains_key(&r.id))
            .map(|(r, fresh)| NewEvent {
                kind: "node.copied",
                actor: Some(actor.id),
                subject: None,
                document: Some(DocId(*fresh)),
                node: Some(NodeId(*fresh)),
                detail: json!({ "from": r.id, "name": r.name, "with": new_top.0 }),
            }),
    );

    // The latest version of each file, its content held until it is claimed.
    let mut versions = Vec::new();
    let mut held: Vec<Held> = Vec::new();
    for (record, fresh) in &chosen {
        if !editors.contains_key(&record.id) {
            continue;
        }
        let doc = DocId(record.id);
        let store = Arc::clone(state.checkpointer());
        let stored = tokio::task::spawn_blocking(move || store.load(doc))
            .await
            .map_err(|e| git_failure(CheckpointError::Git(GitError::new(e))))?
            .map_err(git_failure)?;
        let Some(stored) = stored else {
            continue;
        };
        // Content the malware scanner holds is never copied; nor, from a template, content
        // it has not judged yet.
        if let Content::Blob(blob) = &stored.content {
            let kept = if template {
                db.template_availability(&blob.sha256).await?
            } else {
                db.availability(&blob.sha256).await?
            };
            if let Some(scan) = kept {
                return Err(AccessError::Held(scan));
            }
        }
        let hold = match stored.content {
            Content::Blob(blob) => state.blobs().hold_stored(blob).await.ok_or_else(|| {
                DbError::new(format!(
                    "content {} of document {} is missing from the content store",
                    blob.hex(),
                    doc.0
                ))
            })?,
            Content::Inline(bytes) => state
                .blobs()
                .write_bytes(bytes)
                .await
                .map_err(DbError::new)?,
        };
        let new_doc = DocId(*fresh);
        let file_name = records
            .iter()
            .find(|r| r.id == new_doc.0)
            .map_or_else(|| record.name.clone(), |r| r.name.clone());
        versions.push(CopiedVersion {
            doc: new_doc,
            file_name,
            blob: hold.blob(),
            fields: stored.meta.fields,
        });
        held.push(hold);
    }
    if let Some((library, _)) = &policies {
        for version in &versions {
            check_size(version.blob.size, library)?;
        }
    }
    // The bytes the copy adds to where it goes, every version counting, refused before
    // anything is committed when that site has no room for them.
    let bytes = versions
        .iter()
        .fold(0u64, |sum, v| sum.saturating_add(v.blob.size));
    let reservation = if versions.is_empty() {
        None
    } else {
        Some(
            db.reserve_bytes(place.site, bytes)
                .await
                .map_err(|e| match e {
                    QuotaError::Exceeded => AccessError::QuotaExceeded,
                    QuotaError::Db(e) => AccessError::Db(e),
                })?,
        )
    };
    let wanted: Vec<(BlobRef, DocId)> = versions.iter().map(|v| (v.blob, v.doc)).collect();
    let claims = match state
        .blobs()
        .claim_all(db, &wanted, Origin::EditorSave)
        .await
    {
        Ok(claims) => claims,
        Err(e) => {
            if let Some(reservation) = reservation {
                release(db, reservation).await;
            }
            return Err(DbError::new(e).into());
        }
    };
    // The claims keep the contents now.
    drop(held);

    let undo: Vec<TreeRecord> = records.iter().map(|r| deleted(r, author.clone())).collect();
    let message = format!(
        "Copy {} {} to {}",
        kind_word(node.kind),
        source.name,
        place.name
    );
    // View on everything copied is judged again with the change, ancestors first.
    let mut needs = vec![(destination, Perms::ADD), (id, Perms::VIEW)];
    needs.extend(
        chosen
            .iter()
            .skip(1)
            .map(|(r, _)| (NodeId(r.id), Perms::VIEW)),
    );
    Ok(Plan {
        id: new_top,
        message: message.clone(),
        records,
        undo: undo.clone(),
        needs,
        renamed,
        copies,
        contents: Some(CopiedContents {
            versions,
            claims,
            name: top_name,
            events,
            message,
            undo,
            reservation,
        }),
        ..Plan::default()
    })
}

/// "New from template" (see [`apply`]): the template file `template` copied into `library`,
/// or into `parent` at or below it, through [`plan_copy`], so the quota, name cleaning, the
/// policies of the library it goes into, `add` there, an archived site and held content all
/// hold as for any copy, and content still pending at the scanner is refused even when an
/// editor saved it (`Held(Pending)`). The template must be a live file in a live template library of the
/// same site as `library` (`NotFound` otherwise, as for a template the person cannot view, so
/// nothing of another site is told); `library` must be a library the person can see
/// (`NotFound`), and `parent` a library or folder at or below it (`WrongPlace`). A name given
/// without the template's extension gets it.
async fn plan_from_template(
    state: &AppState,
    actor: &User,
    library: NodeId,
    template: NodeId,
    parent: Option<NodeId>,
    name: Option<String>,
) -> Result<Plan, AccessError> {
    let db = state.db();
    let (place, _) = visible(db, actor, library).await?;
    if place.kind != NodeKind::Library || place.deleted {
        return Err(AccessError::NotFound);
    }
    let (file, _) = visible(db, actor, template).await?;
    let document = db.document(DocId(template.0)).await?;
    let in_template_library = match db.library_of(template).await? {
        Some(home) => db
            .library_settings(home)
            .await?
            .is_some_and(|settings| settings.kind == LibraryKind::Template),
        None => false,
    };
    let Some(document) = document.filter(|_| {
        file.kind == NodeKind::Document
            && !file.deleted
            && file.site == place.site
            && in_template_library
    }) else {
        return Err(AccessError::NotFound);
    };
    let destination = parent.unwrap_or(library);
    if destination != library && !db.is_at_or_below(destination, library).await? {
        return Err(AccessError::WrongPlace);
    }
    let name = name.map(|asked| {
        let asked = asked.trim().to_owned();
        let (_, extension) = split_extension(&file.name, document.editor);
        let has = asked.len() >= extension.len()
            && asked
                .get(asked.len() - extension.len()..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(extension));
        if has {
            asked
        } else {
            format!("{asked}{extension}")
        }
    });
    plan_copy(state, actor, template, destination, name.as_deref(), true).await
}

/// Commits the first versions of the files a copy made, as one commit credited to `actor`,
/// then settles their claims, counts their bytes in the site's usage (its reservation turned
/// into usage), records the revisions and the `node.copied` events. If the commit fails the
/// claims are withdrawn, the reservation given back, the copy is taken back (see
/// [`take_back_copy`]) and the Git error is answered.
async fn store_copied(
    state: &AppState,
    actor: &User,
    contents: CopiedContents,
) -> Result<(), AccessError> {
    let db = state.db();
    if contents.versions.is_empty() {
        record_events(db, &contents.events).await;
        return Ok(());
    }
    let reservation = contents.reservation;
    let author = author_of(actor);
    let message = format!("Copy {}", contents.name);
    let store = Arc::clone(state.checkpointer());
    let versions = contents.versions;
    let written = tokio::task::spawn_blocking(move || {
        let authors = [author.clone()];
        let checkpoints: Vec<Checkpoint<'_>> = versions
            .iter()
            .map(|v| Checkpoint {
                doc: v.doc,
                file_name: &v.file_name,
                blob: v.blob,
                base: None,
                authors: &authors,
                fields: &v.fields,
            })
            .collect();
        let written = store.write_new(&author, &message, &checkpoints);
        (written, versions)
    })
    .await
    .map_err(|e| git_failure(CheckpointError::Git(GitError::new(e))));
    let (revision, versions) = match written {
        Ok((Ok(revision), versions)) => (revision, versions),
        Ok((Err(e), _)) => {
            state.blobs().settle_all(db, &contents.claims, None).await;
            if let Some(reservation) = reservation {
                release(db, reservation).await;
            }
            eprintln!("sharecraft-server: the versions of a copy could not be stored: {e}");
            take_back_copy(state, actor, contents.message, contents.undo).await;
            return Err(git_failure(e));
        }
        Err(e) => {
            state.blobs().settle_all(db, &contents.claims, None).await;
            if let Some(reservation) = reservation {
                release(db, reservation).await;
            }
            take_back_copy(state, actor, contents.message, contents.undo).await;
            return Err(e);
        }
    };
    state
        .blobs()
        .settle_all(db, &contents.claims, Some(&revision))
        .await;
    if let Some(reservation) = reservation {
        commit_reservation(db, reservation).await;
    }
    for version in versions {
        record_first(
            state.checkpointer(),
            db,
            state.events(),
            version.doc,
            &revision,
        )
        .await;
    }
    record_events(db, &contents.events).await;
    Ok(())
}

/// `events` as recorded for the request being served: those of a PC's sync write carry its name
/// (see [`crate::sync::tag`]).
fn tag_events(mut events: Vec<NewEvent>) -> Vec<NewEvent> {
    for event in &mut events {
        event.detail = crate::sync::tag(std::mem::take(&mut event.detail));
    }
    events
}

/// Records `events` on their own, logging a failure.
async fn record_events(db: &Db, events: &[NewEvent]) {
    for event in events {
        if let Err(e) = db.append_event(event).await {
            eprintln!("sharecraft-server: database failure: {e}");
        }
    }
}

/// Takes back a copy whose versions could not be committed: `undo` (its records purged) as a
/// second commit, then mirrored into PostgreSQL, so the copies are tombstones that no list and
/// no bin shows. A take-back that cannot be written or mirrored marks the tree out of step, as
/// [`commit`] does.
async fn take_back_copy(state: &AppState, actor: &User, message: String, undo: Vec<TreeRecord>) {
    let ids: Vec<Uuid> = undo.iter().map(|r| r.id).collect();
    if !take_back(state, author_of(actor), &message, undo.clone()).await {
        state.tree_out_of_step().store(true, Ordering::SeqCst);
        return;
    }
    let rows = match undo.iter().map(to_row).collect::<Result<Vec<_>, _>>() {
        Ok(rows) => rows,
        Err(e) => {
            eprintln!("sharecraft-server: cannot take back a copy: {e}");
            state.tree_out_of_step().store(true, Ordering::SeqCst);
            return;
        }
    };
    let mirrored = state
        .db()
        .apply_nodes(NodeChange {
            rows: &rows,
            ..NodeChange::default()
        })
        .await;
    if let Err(e) = mirrored {
        eprintln!("sharecraft-server: cannot take back a copy in the database: {e}");
        if !repair_ids(state, &ids).await {
            state.tree_out_of_step().store(true, Ordering::SeqCst);
        }
    }
}

/// The Git error for a record that names a node Git does not hold.
fn missing(id: Uuid) -> CheckpointError {
    CheckpointError::InvalidTreeChange(format!("node {id} leads to a node not in the tree"))
}

/// `name`, or the first of `name (2)`, `name (3)` … that `taken` (lower-cased names) does not
/// hold: before the extension for a file opened in `editor`, at the end for a folder.
pub(crate) fn unique_node_name(
    name: &str,
    editor: Option<Editor>,
    taken: &HashSet<String>,
) -> String {
    if let Some(editor) = editor {
        return unique_name(name, editor, taken);
    }
    if !taken.contains(&name.to_lowercase()) {
        return name.to_owned();
    }
    (2u64..)
        .map(|n| fit(name, "", &format!(" ({n})")))
        .find(|candidate| !taken.contains(&candidate.to_lowercase()))
        .unwrap_or_else(|| name.to_owned())
}

/// Every record below `id` in `tree`, deleted ones included, parents before children.
fn below(tree: &[TreeRecord], id: Uuid) -> Vec<&TreeRecord> {
    let mut children: HashMap<Uuid, Vec<&TreeRecord>> = HashMap::new();
    for record in tree {
        if let Some(parent) = record.parent {
            children.entry(parent).or_default().push(record);
        }
    }
    let mut found = Vec::new();
    let mut seen = HashSet::from([id]);
    let mut next = vec![id];
    while let Some(parent) = next.pop() {
        for child in children.get(&parent).map(Vec::as_slice).unwrap_or_default() {
            if seen.insert(child.id) {
                found.push(*child);
                next.push(child.id);
            }
        }
    }
    found
}

/// The node `id` and `actor`'s access to it; `NotFound` unless they have some.
pub(crate) async fn visible(
    db: &Db,
    actor: &User,
    id: NodeId,
) -> Result<(Node, Access), AccessError> {
    let access = db
        .effective_access(actor.id, id)
        .await?
        .ok_or(AccessError::NotFound)?;
    let node = db.node(id).await?.ok_or(AccessError::NotFound)?;
    Ok((node, access))
}

/// `Forbidden` unless `access` holds every permission of `needed`; `Archived` instead when the
/// node's site is archived (see [`Access::require`]).
pub(crate) fn require(access: &Access, needed: Perms) -> Result<(), AccessError> {
    access.require(needed)
}

/// `Exists` if `id` is already used by a node, in Git or PostgreSQL, or by a document.
async fn unused(state: &AppState, id: NodeId) -> Result<(), AccessError> {
    let db = state.db();
    if db.node(id).await?.is_some() || db.document(DocId(id.0)).await?.is_some() {
        return Err(AccessError::Exists);
    }
    let store = Arc::clone(state.checkpointer());
    let in_git = tokio::task::spawn_blocking(move || store.read_tree_record(id.0))
        .await
        .map_err(|e| git_failure(CheckpointError::Git(GitError::new(e))))?
        .map_err(git_failure)?;
    if in_git.is_some() {
        return Err(AccessError::Exists);
    }
    Ok(())
}

/// The record of `id` in Git; `NotFound` if Git has none.
pub(crate) async fn git_record(state: &AppState, id: NodeId) -> Result<TreeRecord, AccessError> {
    let store = Arc::clone(state.checkpointer());
    tokio::task::spawn_blocking(move || store.read_tree_record(id.0))
        .await
        .map_err(|e| git_failure(CheckpointError::Git(GitError::new(e))))?
        .map_err(git_failure)?
        .ok_or(AccessError::NotFound)
}

/// Every record of the tree in Git.
pub(crate) async fn read_tree(
    store: &Arc<dyn Checkpointer>,
) -> Result<Vec<TreeRecord>, CheckpointError> {
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || store.read_tree())
        .await
        .map_err(|e| CheckpointError::Git(GitError::new(e)))?
}

/// Writes `records` as one commit credited to `author`.
async fn write_tree(
    store: &Arc<dyn Checkpointer>,
    author: Author,
    message: String,
    records: Vec<TreeRecord>,
) -> Result<(), CheckpointError> {
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || {
        store
            .write_tree(&TreeChange {
                author: &author,
                message: &message,
                records: &records,
            })
            .map(|_| ())
    })
    .await
    .map_err(|e| CheckpointError::Git(GitError::new(e)))?
}

/// Writes the first settings record for `record` to its independent list ref.
async fn write_list_record(
    store: &Arc<dyn Checkpointer>,
    author: Author,
    message: String,
    record: ListRecord,
) -> Result<(), CheckpointError> {
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || {
        store
            .write_list(&ListChange {
                author: &author,
                message: &message,
                list: record.id,
                expected_tip: None,
                list_record: Some(&record),
                items: &[],
                remove: &[],
            })
            .map(|_| ())
    })
    .await
    .map_err(|error| CheckpointError::Git(GitError::new(error)))?
}

/// Writes `tree` and `sites` records, and removes the records of `removed_sites`, as one commit
/// credited to `author` (see [`crate::Checkpointer::write_sites`]).
pub(crate) async fn write_sites(
    store: &Arc<dyn Checkpointer>,
    author: Author,
    message: String,
    tree: Vec<TreeRecord>,
    sites: Vec<SiteRecord>,
    removed_sites: Vec<Uuid>,
) -> Result<(), CheckpointError> {
    let records = Undo {
        records: tree,
        sites,
        removed_sites,
        ..Undo::default()
    };
    write_records(store, author, message, records).await
}

/// Writes every record of `records` (tree, site, library and template records, and the
/// removals) as one commit credited to `author` (see [`crate::Checkpointer::write_sites`]).
pub(crate) async fn write_records(
    store: &Arc<dyn Checkpointer>,
    author: Author,
    message: String,
    records: Undo,
) -> Result<(), CheckpointError> {
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || {
        let mut change = SitesChange::new(&author, &message);
        change.tree = &records.records;
        change.sites = &records.sites;
        change.removed_sites = &records.removed_sites;
        change.templates = &records.templates;
        change.removed_templates = &records.removed_templates;
        change.org_navigation = records.org_navigation.as_ref();
        change.org_brand = records.org_brand.as_ref();
        change.libraries = &records.libraries;
        change.removed_libraries = &records.removed_libraries;
        store.write_sites(&change).map(|_| ())
    })
    .await
    .map_err(|e| CheckpointError::Git(GitError::new(e)))?
}

/// A Git failure, answered as an unavailable store.
pub(crate) fn git_failure(e: CheckpointError) -> AccessError {
    AccessError::Db(DbError::new(format!("the content tree in Git: {e}")))
}

/// A refusal while adopting, which can only come from data the database already holds.
fn access_to_db(e: AccessError) -> TreeError {
    match e {
        AccessError::Db(e) => TreeError::Db(e),
        other => TreeError::Db(DbError::new(other)),
    }
}

/// The Home site and its Documents library made by an earlier adoption, if Git holds them.
fn find_home(tree: &[TreeRecord]) -> Option<(NodeId, NodeId)> {
    let by_server = |r: &&TreeRecord| r.created.by.id == SERVER_AUTHOR_ID && r.deleted.is_none();
    tree.iter()
        .filter(by_server)
        .filter(|r| r.kind == "site")
        .find_map(|site| {
            tree.iter()
                .filter(by_server)
                .find(|r| r.kind == "library" && r.parent == Some(site.id))
                .map(|library| (NodeId(site.id), NodeId(library.id)))
        })
}

/// `name` made acceptable as a node name: refused, control and invisible format characters
/// (see [`records::is_format_char`]) become `_`, as does
/// a trailing dot (after trailing spaces are trimmed); a name Windows keeps for a device gets
/// `_` after its first part (see [`not_a_device`]); an empty name becomes "Untitled"; a long one
/// is shortened before its extension.
pub(crate) fn clean_name(name: &str, editor: Editor) -> String {
    let replaced: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || is_format_char(c) || REFUSED_CHARS.contains(&c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut cleaned = replaced.trim().to_owned();
    while cleaned.ends_with('.') {
        cleaned.pop();
        cleaned.push('_');
    }
    let cleaned = not_a_device(&cleaned);
    let (stem, extension) = split_extension(&cleaned, editor);
    let stem = if stem.trim().is_empty() {
        "Untitled"
    } else {
        stem
    };
    fit(stem, extension, "")
}

/// The names Windows keeps for devices, whatever follows them after a dot.
const DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// `name`, with `_` after its first part (up to the first dot, without trailing spaces) when
/// that part is a name Windows keeps for a device, in any case: `con.txt` becomes `con_.txt`,
/// so the file can be saved on Windows.
fn not_a_device(name: &str) -> String {
    let first = name.split('.').next().unwrap_or_default();
    let base = first.trim_end();
    if DEVICE_NAMES
        .iter()
        .any(|device| device.eq_ignore_ascii_case(base))
    {
        let rest = name.get(base.len()..).unwrap_or_default();
        format!("{base}_{rest}")
    } else {
        name.to_owned()
    }
}

/// `name` made acceptable as a folder name: refused, control and invisible format characters
/// become `_`, as does
/// a trailing dot (after trailing spaces are trimmed); a name Windows keeps for a device gets
/// `_` after its first part; an empty name becomes "Untitled"; a long one is shortened.
pub(crate) fn clean_folder_name(name: &str) -> String {
    let replaced: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || is_format_char(c) || REFUSED_CHARS.contains(&c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut cleaned = replaced.trim().to_owned();
    while cleaned.ends_with('.') {
        cleaned.pop();
        cleaned.push('_');
    }
    if cleaned.is_empty() {
        return "Untitled".to_owned();
    }
    fit(&not_a_device(&cleaned), "", "")
}

/// `name`, or the first of `name (2)`, `name (3)` … (before the extension) that `taken`, which
/// holds lower-cased names, does not hold.
fn unique_name(name: &str, editor: Editor, taken: &HashSet<String>) -> String {
    if !taken.contains(&name.to_lowercase()) {
        return name.to_owned();
    }
    let (stem, extension) = split_extension(name, editor);
    (2u64..)
        .map(|n| fit(stem, extension, &format!(" ({n})")))
        .find(|candidate| !taken.contains(&candidate.to_lowercase()))
        .unwrap_or_else(|| name.to_owned())
}

/// `stem`, `suffix` and `extension` joined, with `stem` shortened so the whole fits the name
/// length limit.
pub(crate) fn fit(stem: &str, extension: &str, suffix: &str) -> String {
    let room = MAX_NAME_CHARS
        .saturating_sub(extension.chars().count())
        .saturating_sub(suffix.chars().count())
        .max(1);
    let stem: String = stem.chars().take(room).collect();
    format!("{}{suffix}{extension}", stem.trim_end())
}

/// The name before its extension, and the extension with its dot: the editor's own if the
/// name ends with it, otherwise whatever follows the last dot (none for a leading dot).
fn split_extension(name: &str, editor: Editor) -> (&str, &str) {
    if let Some(ext) = editor.native_extension() {
        let start = name.len().saturating_sub(ext.len());
        if name.len() >= ext.len()
            && name
                .get(start..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(ext))
            && let Some(parts) = name.get(..start).zip(name.get(start..))
        {
            return parts;
        }
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    }
}

/// A new, undeleted record.
fn new_record(
    id: NodeId,
    kind: NodeKind,
    parent: Option<NodeId>,
    site: Uuid,
    name: &str,
    by: Author,
) -> TreeRecord {
    TreeRecord {
        schema: TREE_SCHEMA,
        id: id.0,
        kind: kind_word(kind).to_owned(),
        parent: parent.map(|p| p.0),
        site,
        name: name.to_owned(),
        created: Stamp { at: now_text(), by },
        deleted: None,
        bin_stage: None,
        deleted_with: None,
        purged: None,
    }
}

/// `record`, deleted and purged now by `by`: the take-back of a creation, which never reaches
/// the recycle bin.
fn deleted(record: &TreeRecord, by: Author) -> TreeRecord {
    let stamp = Stamp { at: now_text(), by };
    let mut gone = record.clone();
    gone.deleted = Some(stamp.clone());
    gone.deleted_with = Some(record.id);
    gone.bin_stage = None;
    gone.purged = Some(stamp);
    gone
}

/// The `node.created` event of `record`, made by `actor`.
fn created_event(actor: UserId, record: &TreeRecord) -> NewEvent {
    NewEvent {
        kind: "node.created",
        actor: Some(actor),
        subject: None,
        document: None,
        node: Some(NodeId(record.id)),
        detail: json!({ "kind": record.kind, "name": record.name, "parent": record.parent }),
    }
}

/// The event's document: a file's node is its document.
fn document_of(kind: NodeKind, id: NodeId) -> Option<DocId> {
    (kind == NodeKind::Document).then_some(DocId(id.0))
}

/// The word for `kind` in records and commit messages.
fn kind_word(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Site => "site",
        NodeKind::Library => "library",
        NodeKind::List => "list",
        NodeKind::Folder => "folder",
        NodeKind::Document => "document",
    }
}

/// The node kind a record names.
fn parse_kind(word: &str) -> Option<NodeKind> {
    [
        NodeKind::Site,
        NodeKind::Library,
        NodeKind::List,
        NodeKind::Folder,
        NodeKind::Document,
    ]
    .into_iter()
    .find(|kind| kind_word(*kind) == word)
}

/// The commit author for `user`.
pub(crate) fn author_of(user: &User) -> Author {
    Author {
        id: user.id.0.to_string(),
        name: credited_name(&user.name),
    }
}

/// The commit author for changes the server makes on its own.
pub(crate) fn server_author() -> Author {
    Author {
        id: SERVER_AUTHOR_ID.to_owned(),
        name: SERVER_AUTHOR_NAME.to_owned(),
    }
}

/// Now, as a record's timestamp.
pub(crate) fn now_text() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

/// A record as PostgreSQL holds it.
pub(crate) fn to_row(record: &TreeRecord) -> Result<NodeRow, String> {
    let kind = parse_kind(&record.kind)
        .ok_or_else(|| format!("node {} has an unknown kind {:?}", record.id, record.kind))?;
    let time = |text: &str| {
        OffsetDateTime::parse(text, &Rfc3339)
            .map_err(|e| format!("node {} has an unreadable time {text:?}: {e}", record.id))
    };
    let user = |author: &Author| Uuid::parse_str(&author.id).ok().map(UserId);
    Ok(NodeRow {
        id: NodeId(record.id),
        kind,
        parent: record.parent.map(NodeId),
        site: NodeId(record.site),
        name: record.name.clone(),
        deleted_at: record.deleted.as_ref().map(|d| time(&d.at)).transpose()?,
        deleted_by: record.deleted.as_ref().and_then(|d| user(&d.by)),
        created_by: user(&record.created.by),
        created_at: time(&record.created.at)?,
        deleted_with: record.deleted_with.map(NodeId),
        bin_stage: record.bin_stage.map(i16::from),
        purged_at: record.purged.as_ref().map(|p| time(&p.at)).transpose()?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn reserved_device_names_get_an_underscore() {
        assert_eq!(clean_name("CON.txt", Editor::Text), "CON_.txt");
        assert_eq!(clean_name("com1.tar.txt", Editor::Text), "com1_.tar.txt");
        assert_eq!(clean_name("nul", Editor::Text), "nul_");
        assert_eq!(clean_name("aux .txt", Editor::Text), "aux_.txt");
        assert_eq!(clean_name("lpt9. ", Editor::Text), "lpt9_");
        assert_eq!(clean_name("COM0.txt", Editor::Text), "COM0.txt");
        assert_eq!(clean_name("CONSOLE.txt", Editor::Text), "CONSOLE.txt");
        assert_eq!(clean_folder_name("Prn"), "Prn_");
        assert_eq!(clean_folder_name("notes. . "), "notes. _");
    }

    #[test]
    fn names_are_cleaned_and_made_unique() {
        assert_eq!(clean_name("x:y.docx", Editor::WordCraft), "x_y.docx");
        assert_eq!(clean_name("a?b*c", Editor::Text), "a_b_c");
        // Invisible and direction-changing characters cannot disguise an extension.
        assert_eq!(
            clean_name("Invoice\u{202E}fdp.exe", Editor::Other),
            "Invoice_fdp.exe"
        );
        assert_eq!(
            clean_name("a\u{200B}b\u{FEFF}\u{2066}c.txt", Editor::Text),
            "a_b__c.txt"
        );
        assert_eq!(clean_folder_name("Q3\u{200F}\u{061C}"), "Q3__");
        assert_eq!(clean_name("notes.", Editor::Text), "notes_");
        assert_eq!(clean_name("  ", Editor::Text), "Untitled");
        assert_eq!(clean_name(".xlsx", Editor::GridCraft), "Untitled.xlsx");
        let long = "a".repeat(200) + ".xlsx";
        assert_eq!(
            clean_name(&long, Editor::GridCraft).chars().count(),
            MAX_NAME_CHARS
        );
        let taken: HashSet<String> = ["a.xlsx".to_owned(), "a (2).xlsx".to_owned()].into();
        assert_eq!(
            unique_name("A.xlsx", Editor::GridCraft, &taken),
            "A (3).xlsx"
        );
        assert_eq!(unique_name("b.xlsx", Editor::GridCraft, &taken), "b.xlsx");
        let taken: HashSet<String> = ["m.solidcraft.json".to_owned()].into();
        assert_eq!(
            unique_name("M.solidcraft.json", Editor::SolidCraft, &taken),
            "M (2).solidcraft.json"
        );
        for name in ["x_y.docx", "a_b_c", "notes_", "Untitled.xlsx"] {
            assert!(validate_node_name(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn committed_list_answer_is_built_from_its_record() -> Result<(), records::DbError> {
        let id = NodeId(Uuid::new_v4());
        let site = NodeId(Uuid::new_v4());
        let actor = UserId(Uuid::new_v4());
        let record = TreeRecord {
            schema: TREE_SCHEMA,
            id: id.0,
            kind: "list".into(),
            parent: Some(site.0),
            site: site.0,
            name: "Orders".into(),
            created: Stamp {
                at: "2026-12-04T12:00:00Z".into(),
                by: Author {
                    id: actor.0.to_string(),
                    name: "Ann".into(),
                },
            },
            deleted: None,
            deleted_with: None,
            bin_stage: None,
            purged: None,
        };

        let node = node_from_created_record(&record)?;

        assert_eq!(node.id, id);
        assert_eq!(node.parent, Some(site));
        assert_eq!(node.site, site);
        assert_eq!(node.name, "Orders");
        assert_eq!(node.created_by, Some(actor));
        assert!(!node.deleted);
        Ok(())
    }

    #[test]
    fn committed_list_answer_falls_back_when_the_database_read_fails()
    -> Result<(), records::DbError> {
        let id = NodeId(Uuid::new_v4());
        let site = NodeId(Uuid::new_v4());
        let record = TreeRecord {
            schema: TREE_SCHEMA,
            id: id.0,
            kind: "list".into(),
            parent: Some(site.0),
            site: site.0,
            name: "Orders".into(),
            created: Stamp {
                at: "2026-12-04T12:00:00Z".into(),
                by: Author {
                    id: Uuid::new_v4().to_string(),
                    name: "Ann".into(),
                },
            },
            deleted: None,
            deleted_with: None,
            bin_stage: None,
            purged: None,
        };
        let fallback = node_from_created_record(&record)?;

        let answer = created_list_answer(
            Err(records::DbError::new("answer read failed")),
            fallback.clone(),
            id,
        );

        assert_eq!(answer, fallback);
        Ok(())
    }
}
