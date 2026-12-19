#![forbid(unsafe_code)]
//! The revision store: the only code that writes to Git.
//!
//! A [`Checkpoint`] of one document becomes one Git commit holding a pointer to its content and
//! a JSON metadata file; a [`TreeChange`] becomes one commit of node records. See
//! [`RevisionStore`] for the repository layout. The bytes themselves live in the content store
//! ([`BlobStore`]), named by their SHA-256; versions saved before it existed keep their bytes
//! inline in Git and are read as before.

mod blobs;
pub mod brand;
mod libraries;
mod lists;
mod meta;
mod schema;
mod sites;
mod store;
mod tree;
mod views;

use std::fmt;
use std::str::FromStr;

use collab_core::ids::DocId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use blobs::{BlobError, BlobRef, BlobStore, Content, hex, parse_hex};
pub use libraries::{
    HERO_POINT_MAX, HERO_ZOOM_MAX, HERO_ZOOM_MIN, HeroFrame, LIBRARY_KINDS, LIBRARY_SCHEMA,
    LibraryFields, LibraryRecord,
};
pub use lists::{
    ItemRecord, ItemVersion, ListChange, ListRecord, ListRepairScope, ListRepairSnapshot, TypeRef,
    VersionedItem, accepted_item_change, list_ref,
};
pub use meta::{Author, Meta};
pub use schema::{
    Choice, ColumnKind, ColumnRecord, Decimal, FieldUse, GroupDef, Level, ParseDecimalError,
    Replacement, SCHEMA_REF, SchemaChange, SchemaDefinitionKind, SchemaReadFailure, SchemaSnapshot,
    TypeChange, TypeRecord,
};
pub use sites::{
    HubRecord, MAX_DESCRIPTION_CHARS, MAX_TEMPLATE_NAME_CHARS, NavItem, NavTarget, OrgNavigation,
    SITE_KINDS, SITE_SCHEMA, SiteRecord, SiteTheme, SitesChange, TemplateBody, TemplateFolder,
    TemplateLibrary, TemplateNavItem, TemplateNavTarget, TemplateRecord,
};
pub use store::{RevisionStore, is_valid_author_name};
pub use tree::{Stamp, TREE_MOVE_MESSAGE, TreeChange, TreeMove, TreeRecord};
pub use views::{
    Condition, Filter, Kanban, RelativePeriod, SortKey, ViewColumn, ViewMode, ViewRecord,
    ViewShapeError,
};

/// A Git commit identifier: 40 lowercase hexadecimal characters.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RevisionId(String);

/// The text was not 40 lowercase hexadecimal characters.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a revision id is 40 lowercase hexadecimal characters")]
pub struct ParseRevisionIdError;

impl RevisionId {
    pub(crate) fn from_oid(oid: gix::ObjectId) -> Self {
        RevisionId(oid.to_string())
    }

    pub(crate) fn to_oid(&self) -> Result<gix::ObjectId, GitError> {
        gix::ObjectId::from_hex(self.0.as_bytes()).map_err(GitError::new)
    }
}

impl FromStr for RevisionId {
    type Err = ParseRevisionIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let ok = s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if ok {
            Ok(RevisionId(s.to_owned()))
        } else {
            Err(ParseRevisionIdError)
        }
    }
}

impl TryFrom<String> for RevisionId {
    type Error = ParseRevisionIdError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<RevisionId> for String {
    fn from(id: RevisionId) -> String {
        id.0
    }
}

impl fmt::Display for RevisionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The Git storage layer failed.
///
/// Carries the underlying error as text, so callers do not depend on the Git library used.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct GitError(String);

impl GitError {
    /// A Git failure described by `cause`.
    pub fn new(cause: impl fmt::Display) -> Self {
        GitError(cause.to_string())
    }
}

impl From<gix::Error> for GitError {
    fn from(e: gix::Error) -> Self {
        GitError::new(e)
    }
}

impl From<gix::Error> for CheckpointError {
    fn from(e: gix::Error) -> Self {
        CheckpointError::Git(e.into())
    }
}

/// A request to store the current state of one document.
#[derive(Clone, Debug)]
pub struct Checkpoint<'a> {
    /// The document.
    pub doc: DocId,
    /// Display file name: non-empty, no `/`, `\` or control characters.
    pub file_name: &'a str,
    /// The content, already in the content store; Git stores a pointer to it.
    pub blob: BlobRef,
    /// The revision this state was derived from; `None` for a document with no revision yet.
    pub base: Option<&'a RevisionId>,
    /// Who contributed; the first is the commit author. Must not be empty.
    pub authors: &'a [Author],
    /// Free-form document fields stored in the metadata.
    pub fields: &'a Map<String, Value>,
}

/// What a checkpoint did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A new commit was made.
    Written(RevisionId),
    /// Content (compared by hash and size), file name and fields equal the stored ones;
    /// nothing was written.
    Unchanged(RevisionId),
}

/// Why a checkpoint or read failed.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointError {
    /// `base` is not the document's current revision.
    #[error("checkpoint is based on a stale revision")]
    Stale {
        /// The document's current revision, if it has one.
        current: Option<RevisionId>,
    },
    /// `authors` was empty.
    #[error("a checkpoint needs at least one author")]
    NoAuthors,
    /// An author's `id` or `name` is empty or contains forbidden characters.
    #[error("invalid author")]
    InvalidAuthor,
    /// `file_name` was empty or contained a separator or control character.
    #[error("invalid file name")]
    InvalidFileName,
    /// A tree change had no records, or a record with an unknown schema or kind.
    #[error("invalid tree change: {0}")]
    InvalidTreeChange(String),
    /// A schema change had no records, or contained an invalid column or content type.
    #[error("invalid schema change: {0}")]
    InvalidSchemaChange(String),
    /// The checkpointer does not keep a content tree.
    #[error("this checkpointer does not support the content tree")]
    Unsupported,
    /// Git failed.
    #[error("git error: {0}")]
    Git(#[from] GitError),
    /// Metadata could not be encoded.
    #[error("metadata error: {0}")]
    Json(#[from] serde_json::Error),
    /// The commit `revision` holds part of the document but not both a content file and a
    /// readable metadata file.
    #[error("revision {revision} is corrupt: {reason}")]
    Corrupt {
        /// The unreadable commit.
        revision: RevisionId,
        /// What is wrong with it.
        reason: String,
    },
}

/// What one revision of a document is: who made it, when, and the metadata it stored.
#[derive(Clone, Debug, PartialEq)]
pub struct RevisionInfo {
    /// The commit.
    pub revision: RevisionId,
    /// The document.
    pub doc: DocId,
    /// When it was committed, in seconds since the Unix epoch.
    pub committed_at: i64,
    /// Everyone credited on this revision: the commit author, then each `Co-authored-by`
    /// trailer, in order.
    pub authors: Vec<Author>,
    /// The display file name stored with it.
    pub file_name: String,
    /// The document fields stored with it.
    pub fields: Map<String, Value>,
    /// The content it points at; `None` for an old version whose bytes are inline in Git.
    pub blob: Option<BlobRef>,
    /// The content's size in bytes, inline or not.
    pub size: u64,
}

/// A stored revision of a document.
#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    /// The revision read.
    pub revision: RevisionId,
    /// The content: a pointer into the content store, or an old version's inline bytes.
    pub content: Content,
    /// The metadata.
    pub meta: Meta,
}
