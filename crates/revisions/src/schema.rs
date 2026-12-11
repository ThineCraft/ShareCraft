//! Column and content-type definitions, versioned on `refs/sharecraft/schema`.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use gix::object::tree::EntryKind;
use gix::refs::Target;
use gix::refs::transaction::PreviousValue;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::sites::{file_bytes, read_sharded};
use crate::store::{RevisionStore, corrupt, read_blob, ref_target, signature, valid_author};
use crate::tree::{Stamp, shard};
use crate::{CheckpointError, GitError, RevisionId};

/// The ref containing all column and content-type definitions.
pub const SCHEMA_REF: &str = "refs/sharecraft/schema";
const SCHEMA_VERSION: u32 = 1;
const COLUMNS_DIR: &str = "columns";
const TYPES_DIR: &str = "types";
const MAX_FIELDS: usize = 200;
const MAX_GROUP_DEPTH: usize = 5;

/// Whether a definition belongs to the organisation or to one site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Available across the organisation.
    Org,
    /// Belongs to the named site.
    Site(Uuid),
}

/// A decimal kept as text so JSON storage cannot round it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Decimal(String);

impl Decimal {
    /// The validated decimal text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Decimal {
    type Err = ParseDecimalError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let unsigned = value.strip_prefix(['-', '+']).unwrap_or(value);
        let mut parts = unsigned.split('.');
        let whole = parts.next().unwrap_or_default();
        let fraction = parts.next();
        let valid = !whole.is_empty()
            && whole.bytes().all(|byte| byte.is_ascii_digit())
            && fraction.is_none_or(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            })
            && parts.next().is_none();
        valid
            .then(|| Decimal(value.to_owned()))
            .ok_or(ParseDecimalError)
    }
}

impl TryFrom<String> for Decimal {
    type Error = ParseDecimalError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<Decimal> for String {
    fn from(value: Decimal) -> Self {
        value.0
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Text that is not a plain decimal number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a decimal must contain digits with an optional sign and fractional part")]
pub struct ParseDecimalError;

/// One choice offered by a choice column.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    /// The stored and displayed value.
    pub value: String,
    /// An optional display colour.
    pub colour: Option<String>,
}

/// A column's value kind and its settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ColumnKind {
    /// Text, on one line or several.
    Text {
        /// Whether the editor accepts several lines.
        multiline: bool,
        /// The largest accepted character count.
        max_length: u32,
    },
    /// An arbitrary decimal number.
    Number {
        /// Fixed decimal places, or unrestricted when absent.
        decimals: Option<u8>,
        /// The inclusive minimum.
        min: Option<Decimal>,
        /// The inclusive maximum.
        max: Option<Decimal>,
    },
    /// A monetary decimal.
    Currency {
        /// The currency code.
        code: String,
        /// Fixed decimal places, from zero through four.
        decimals: u8,
    },
    /// A calendar date, optionally including a time.
    Date {
        /// Whether the value includes a time.
        time: bool,
    },
    /// A boolean value.
    YesNo {
        /// The default value.
        default: bool,
    },
    /// One or several values selected from a fixed set.
    Choice {
        /// Choices in display order.
        choices: Vec<Choice>,
        /// Whether several choices may be selected.
        multiple: bool,
    },
    /// One or several people or groups.
    Person {
        /// Whether several principals may be selected.
        multiple: bool,
        /// Whether groups may be selected too.
        groups: bool,
    },
    /// An item in another list.
    Lookup {
        /// The target list.
        list: Uuid,
        /// The target column shown to readers.
        shown: Uuid,
    },
}

/// A reusable column definition stored under `columns/`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColumnRecord {
    /// Format version; currently 1.
    pub schema: u32,
    /// The column's lasting identifier.
    pub id: Uuid,
    /// Where the definition belongs.
    pub level: Level,
    /// Display name.
    pub name: String,
    /// Explanatory text.
    pub description: String,
    /// Gallery group used to find the column.
    pub group: String,
    /// Value kind and settings.
    pub kind: ColumnKind,
    /// When and by whom it was created.
    pub created: Stamp,
    /// Its latest change, if any.
    pub changed: Option<Stamp>,
}

/// How a column is used by a content type.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FieldUse {
    /// The column definition.
    pub column: Uuid,
    /// Whether an item must contain a value.
    pub required: bool,
    /// Whether the field is hidden from ordinary forms.
    pub hidden: bool,
    /// The value supplied when none is entered.
    pub default: Option<Value>,
    /// Whether ordinary editors may change it.
    pub read_only: bool,
    /// Whether lists index it.
    pub indexed: bool,
    /// Whether its value must be unique within a list.
    pub unique: bool,
}

/// A named group of fields and nested groups.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupDef {
    /// The group's lasting identifier.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Whether an item may hold several entries of the group.
    pub repeating: bool,
    /// Fields directly in this group.
    pub fields: Vec<FieldUse>,
    /// Groups directly in this group.
    pub groups: Vec<GroupDef>,
}

/// One difference between a derived type and its parent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum TypeChange {
    /// Add a field to the item or to a group.
    AddField {
        /// The containing group, or the item when absent.
        under: Option<Uuid>,
        /// The field use to add.
        field: FieldUse,
    },
    /// Add a group to the item or to another group.
    AddGroup {
        /// The containing group, or the item when absent.
        under: Option<Uuid>,
        /// The group to add.
        group: GroupDef,
    },
    /// Remove a column use or group.
    Remove {
        /// The column or group identifier.
        id: Uuid,
    },
    /// Change how a column is used.
    ChangeUse {
        /// The column whose use changes.
        column: Uuid,
        /// The replacement use.
        field: FieldUse,
    },
}

/// A base or derived content-type definition stored under `types/`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TypeRecord {
    /// Format version; currently 1.
    pub schema: u32,
    /// The type's lasting identifier.
    pub id: Uuid,
    /// Where the definition belongs.
    pub level: Level,
    /// Display name.
    pub name: String,
    /// Explanatory text.
    pub description: String,
    /// The inherited type, for a derived type.
    pub parent: Option<Uuid>,
    /// Monotonically increasing structure version.
    pub version: u32,
    /// Fields of a base type; empty for a derived type.
    pub fields: Vec<FieldUse>,
    /// Groups of a base type; empty for a derived type.
    pub groups: Vec<GroupDef>,
    /// Differences of a derived type; empty for a base type.
    pub changes: Vec<TypeChange>,
    /// When and by whom it was created.
    pub created: Stamp,
    /// Its latest change, if any.
    pub changed: Option<Stamp>,
}

/// One commit of column and content-type definitions.
#[derive(Clone, Debug)]
pub struct SchemaChange<'a> {
    /// Who made the change; the commit author.
    pub author: &'a crate::Author,
    /// Commit message.
    pub message: &'a str,
    /// The schema ref tip from which the change was prepared.
    pub expected_tip: Option<&'a RevisionId>,
    /// Columns to replace or add.
    pub columns: &'a [ColumnRecord],
    /// Types to replace or add.
    pub types: &'a [TypeRecord],
    /// Column records to remove, for taking back a creation.
    pub removed_columns: &'a [Uuid],
    /// Type records to remove, for taking back a creation.
    pub removed_types: &'a [Uuid],
}

/// Which kind of schema definition could not be read during tolerant reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaDefinitionKind {
    /// A reusable column definition.
    Column,
    /// A content-type definition.
    Type,
}

/// One schema definition rejected while the other definitions were read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaReadFailure {
    /// Whether the rejected file was a column or content type.
    pub kind: SchemaDefinitionKind,
    /// Identifier parsed from the file name, when it was a UUID JSON path.
    pub id: Option<Uuid>,
    /// The corruption or validation error.
    pub error: String,
}

/// Valid schema definitions and per-file failures from a tolerant reconciliation read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SchemaSnapshot {
    /// Valid current column definitions.
    pub columns: Vec<ColumnRecord>,
    /// Valid current content-type definitions.
    pub types: Vec<TypeRecord>,
    /// Invalid definition files that were skipped.
    pub failures: Vec<SchemaReadFailure>,
}

fn valid_name(name: &str) -> bool {
    let trimmed = name.trim();
    (1..=120).contains(&trimmed.chars().count())
        && trimmed == name
        && !trimmed.ends_with('.')
        && !trimmed
            .chars()
            .any(|character| character.is_control() || "\"*:<>?/\\|".contains(character))
}

impl ColumnRecord {
    /// Checks whether this record can be stored in the schema ref.
    ///
    /// # Errors
    /// Returns a short description when the schema version, name, or kind settings are invalid.
    pub fn validate(&self) -> Result<(), String> {
        self.problem().map_or(Ok(()), Err)
    }

    fn problem(&self) -> Option<String> {
        if self.schema != SCHEMA_VERSION {
            return Some(format!("unknown schema {}", self.schema));
        }
        if !valid_name(&self.name) {
            return Some(format!("invalid column name {:?}", self.name));
        }
        match &self.kind {
            ColumnKind::Text {
                multiline,
                max_length,
            } if *max_length == 0 || *max_length > if *multiline { 65_536 } else { 4_000 } => {
                Some(format!("invalid text maximum {max_length}"))
            }
            ColumnKind::Currency { code, decimals }
                if code.len() != 3
                    || !code.bytes().all(|byte| byte.is_ascii_uppercase())
                    || *decimals > 4 =>
            {
                Some(format!(
                    "invalid currency settings {code:?}, {decimals} decimals"
                ))
            }
            ColumnKind::Choice { choices, .. } if choices.len() > 200 => {
                Some("more than 200 choices".into())
            }
            _ => None,
        }
    }
}

fn group_problem(
    group: &GroupDef,
    depth: usize,
    field_count: &mut usize,
    group_ids: &mut HashSet<Uuid>,
) -> Option<String> {
    if depth > MAX_GROUP_DEPTH {
        return Some("groups nested more than 5 deep".into());
    }
    if !valid_name(&group.name) {
        return Some(format!("invalid group name {:?}", group.name));
    }
    if !group_ids.insert(group.id) {
        return Some(format!("group {} used twice", group.id));
    }
    *field_count = field_count.saturating_add(group.fields.len());
    for child in &group.groups {
        if let Some(problem) = group_problem(child, depth + 1, field_count, group_ids) {
            return Some(problem);
        }
    }
    None
}

impl TypeRecord {
    /// Checks whether this record can be stored in the schema ref.
    ///
    /// # Errors
    /// Returns a short description when the schema version, name, version, shape, or limits are
    /// invalid.
    pub fn validate(&self) -> Result<(), String> {
        self.problem().map_or(Ok(()), Err)
    }

    fn problem(&self) -> Option<String> {
        if self.schema != SCHEMA_VERSION {
            return Some(format!("unknown schema {}", self.schema));
        }
        if !valid_name(&self.name) {
            return Some(format!("invalid type name {:?}", self.name));
        }
        if self.version == 0 {
            return Some("type version is zero".into());
        }
        match self.parent {
            None if !self.changes.is_empty() => {
                return Some("a base type has derived changes".into());
            }
            Some(_) if !self.fields.is_empty() || !self.groups.is_empty() => {
                return Some("a derived type has base fields or groups".into());
            }
            // A derived type with no changes is its parent under another name; saving can leave
            // one, when a remove-then-add collapses to nothing or a stale change is dropped.
            _ => {}
        }
        let mut fields = self.fields.len();
        let mut groups = HashSet::new();
        for group in &self.groups {
            if let Some(problem) = group_problem(group, 1, &mut fields, &mut groups) {
                return Some(problem);
            }
        }
        for change in &self.changes {
            match change {
                TypeChange::AddField { .. } => fields = fields.saturating_add(1),
                TypeChange::AddGroup { group, .. } => {
                    if let Some(problem) = group_problem(group, 1, &mut fields, &mut groups) {
                        return Some(problem);
                    }
                }
                TypeChange::Remove { .. } | TypeChange::ChangeUse { .. } => {}
            }
        }
        (fields > MAX_FIELDS).then(|| format!("type has {fields} fields, more than 200"))
    }
}

fn column_path(id: Uuid) -> String {
    format!("{COLUMNS_DIR}/{}/{id}.json", shard(id))
}

fn type_path(id: Uuid) -> String {
    format!("{TYPES_DIR}/{}/{id}.json", shard(id))
}

fn definition_id(path: &str) -> Option<Uuid> {
    path.rsplit('/')
        .next()
        .and_then(|file| file.strip_suffix(".json"))
        .and_then(|id| Uuid::parse_str(id).ok())
}

pub(crate) fn ref_tip<'a>(
    repo: &'a gix::Repository,
    name: &str,
) -> Result<Option<gix::Commit<'a>>, GitError> {
    Ok(match repo.try_find_reference(name)? {
        Some(mut reference) => Some(reference.peel_to_commit()?),
        None => None,
    })
}

pub(crate) fn commit_on_ref(
    repo: &gix::Repository,
    parent: Option<&gix::Commit<'_>>,
    author: &crate::Author,
    message: &str,
    name: &str,
    edit: impl FnOnce(&mut gix::object::tree::Editor<'_>) -> Result<(), CheckpointError>,
) -> Result<gix::ObjectId, CheckpointError> {
    let root = match parent {
        Some(commit) => commit.tree_id()?.detach(),
        None => gix::ObjectId::empty_tree(repo.object_hash()),
    };
    let mut editor = repo.edit_tree(root)?;
    edit(&mut editor)?;
    let tree = editor.write()?.detach();
    let signature = signature(author);
    let parent_id = parent.map(|commit| commit.id().detach());
    let mut commit_message = message.to_owned();
    if !commit_message.ends_with('\n') {
        commit_message.push('\n');
    }
    let commit = gix::objs::Commit {
        tree,
        parents: parent_id.into_iter().collect(),
        author: signature.clone(),
        committer: signature,
        encoding: None,
        message: commit_message.into(),
        extra_headers: Vec::new(),
    };
    let oid = repo.write_object(&commit)?.detach();
    let expected = parent_id.map_or(PreviousValue::MustNotExist, |id| {
        PreviousValue::MustExistAndMatch(Target::Object(id))
    });
    repo.reference(name, oid, expected, "checkpoint")?;
    Ok(oid)
}

fn parse_column(
    commit: &gix::Commit<'_>,
    path: &str,
    bytes: &[u8],
) -> Result<ColumnRecord, CheckpointError> {
    let record: ColumnRecord = serde_json::from_slice(bytes)
        .map_err(|error| corrupt(commit, format!("{path} cannot be read: {error}")))?;
    if let Some(problem) = record.problem() {
        return Err(corrupt(commit, format!("{path}: {problem}")));
    }
    if column_path(record.id) != path {
        return Err(corrupt(
            commit,
            format!("{path} holds the column {}", record.id),
        ));
    }
    Ok(record)
}

fn parse_type(
    commit: &gix::Commit<'_>,
    path: &str,
    bytes: &[u8],
) -> Result<TypeRecord, CheckpointError> {
    let record: TypeRecord = serde_json::from_slice(bytes)
        .map_err(|error| corrupt(commit, format!("{path} cannot be read: {error}")))?;
    if let Some(problem) = record.problem() {
        return Err(corrupt(commit, format!("{path}: {problem}")));
    }
    if type_path(record.id) != path {
        return Err(corrupt(
            commit,
            format!("{path} holds the type {}", record.id),
        ));
    }
    Ok(record)
}

impl RevisionStore {
    /// Stores column and content-type records as one commit on [`SCHEMA_REF`].
    ///
    /// # Errors
    /// `Stale` when `expected_tip` is not current, `InvalidSchemaChange` for an empty or invalid
    /// change, `InvalidAuthor` for a bad author, otherwise an encoding or Git error.
    pub fn write_schema(&self, change: &SchemaChange<'_>) -> Result<RevisionId, CheckpointError> {
        if change.columns.is_empty()
            && change.types.is_empty()
            && change.removed_columns.is_empty()
            && change.removed_types.is_empty()
        {
            return Err(CheckpointError::InvalidSchemaChange(
                "a schema change needs at least one record".into(),
            ));
        }
        if !valid_author(change.author) {
            return Err(CheckpointError::InvalidAuthor);
        }
        let mut ids = HashSet::new();
        let mut files = Vec::with_capacity(change.columns.len() + change.types.len());
        for record in change.columns {
            if !ids.insert(record.id) {
                return Err(CheckpointError::InvalidSchemaChange(format!(
                    "column {} given twice",
                    record.id
                )));
            }
            if let Err(problem) = record.validate() {
                return Err(CheckpointError::InvalidSchemaChange(problem));
            }
            files.push((column_path(record.id), file_bytes(record)?));
        }
        ids.clear();
        for record in change.types {
            if !ids.insert(record.id) {
                return Err(CheckpointError::InvalidSchemaChange(format!(
                    "type {} given twice",
                    record.id
                )));
            }
            if let Err(problem) = record.validate() {
                return Err(CheckpointError::InvalidSchemaChange(problem));
            }
            files.push((type_path(record.id), file_bytes(record)?));
        }
        let mut removed = Vec::with_capacity(
            change
                .removed_columns
                .len()
                .saturating_add(change.removed_types.len()),
        );
        ids.clear();
        ids.extend(change.columns.iter().map(|record| record.id));
        for id in change.removed_columns {
            if !ids.insert(*id) {
                return Err(CheckpointError::InvalidSchemaChange(format!(
                    "column {id} is both written and removed, or removed twice"
                )));
            }
            removed.push(column_path(*id));
        }
        ids.clear();
        ids.extend(change.types.iter().map(|record| record.id));
        for id in change.removed_types {
            if !ids.insert(*id) {
                return Err(CheckpointError::InvalidSchemaChange(format!(
                    "type {id} is both written and removed, or removed twice"
                )));
            }
            removed.push(type_path(*id));
        }
        let _guard = self.lock();
        let repo = self.repo()?;
        let current = ref_target(&repo, SCHEMA_REF)?;
        let expected = change.expected_tip.map(RevisionId::to_oid).transpose()?;
        if current != expected {
            return Err(CheckpointError::Stale {
                current: current.map(RevisionId::from_oid),
            });
        }
        let parent = ref_tip(&repo, SCHEMA_REF)?;
        for record in change.types {
            let path = type_path(record.id);
            let stored = match parent.as_ref() {
                Some(parent) => read_blob(&parent.tree()?, &path)?
                    .map(|bytes| parse_type(parent, &path, &bytes))
                    .transpose()?,
                None => None,
            };
            let expected_version = match stored {
                Some(stored) => stored.version.checked_add(1).ok_or_else(|| {
                    CheckpointError::InvalidSchemaChange(format!(
                        "type {} cannot rise above version {}",
                        record.id, stored.version
                    ))
                })?,
                None => 1,
            };
            if record.version != expected_version {
                return Err(CheckpointError::InvalidSchemaChange(format!(
                    "type {} must have version {expected_version}, got {}",
                    record.id, record.version
                )));
            }
        }
        let oid = commit_on_ref(
            &repo,
            parent.as_ref(),
            change.author,
            change.message,
            SCHEMA_REF,
            |editor| {
                for path in removed {
                    editor.remove(path.as_str())?;
                }
                for (path, bytes) in files {
                    let blob = repo.write_blob(&bytes)?.detach();
                    editor.upsert(path, EntryKind::Blob, blob)?;
                }
                Ok(())
            },
        )?;
        Ok(RevisionId::from_oid(oid))
    }

    /// Reads all column and content-type records from [`SCHEMA_REF`].
    ///
    /// # Errors
    /// `Corrupt` for an unreadable or misplaced record, otherwise the Git error.
    pub fn read_schema(&self) -> Result<(Vec<ColumnRecord>, Vec<TypeRecord>), CheckpointError> {
        let repo = self.repo()?;
        let Some(commit) = ref_tip(&repo, SCHEMA_REF)? else {
            return Ok((Vec::new(), Vec::new()));
        };
        Ok((
            read_sharded(&repo, &commit, COLUMNS_DIR, parse_column)?,
            read_sharded(&repo, &commit, TYPES_DIR, parse_type)?,
        ))
    }

    /// Reads valid current definitions while reporting corrupt definition files individually.
    ///
    /// Git traversal failures still fail the whole read; JSON, validation, and path failures are
    /// returned in [`SchemaSnapshot::failures`] so start-up can isolate affected lists.
    ///
    /// # Errors
    /// Returns a Git error when the schema ref or one of its trees cannot be read.
    pub fn read_schema_for_reconcile(&self) -> Result<SchemaSnapshot, CheckpointError> {
        let repo = self.repo()?;
        let Some(commit) = ref_tip(&repo, SCHEMA_REF)? else {
            return Ok(SchemaSnapshot::default());
        };
        let columns = read_sharded(&repo, &commit, COLUMNS_DIR, |commit, path, bytes| {
            Ok((path.to_owned(), parse_column(commit, path, bytes)))
        })?;
        let types = read_sharded(&repo, &commit, TYPES_DIR, |commit, path, bytes| {
            Ok((path.to_owned(), parse_type(commit, path, bytes)))
        })?;
        let mut snapshot = SchemaSnapshot::default();
        for (path, result) in columns {
            match result {
                Ok(record) => snapshot.columns.push(record),
                Err(error) => snapshot.failures.push(SchemaReadFailure {
                    kind: SchemaDefinitionKind::Column,
                    id: definition_id(&path),
                    error: error.to_string(),
                }),
            }
        }
        for (path, result) in types {
            match result {
                Ok(record) => snapshot.types.push(record),
                Err(error) => snapshot.failures.push(SchemaReadFailure {
                    kind: SchemaDefinitionKind::Type,
                    id: definition_id(&path),
                    error: error.to_string(),
                }),
            }
        }
        Ok(snapshot)
    }

    /// The commit currently named by [`SCHEMA_REF`], or `None` before the first schema change.
    ///
    /// # Errors
    /// Returns a Git error if the ref cannot be read.
    pub fn schema_tip(&self) -> Result<Option<RevisionId>, CheckpointError> {
        let repo = self.repo()?;
        Ok(ref_target(&repo, SCHEMA_REF)?.map(RevisionId::from_oid))
    }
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
    use crate::store::{MAIN, ref_target};
    use crate::{Author, CheckpointError, RevisionStore, Stamp};
    use uuid::Uuid;

    fn ann() -> Author {
        Author {
            id: "u1".into(),
            name: "Ann".into(),
        }
    }

    fn stamp() -> Stamp {
        Stamp {
            at: "2026-12-03T12:00:00Z".into(),
            by: ann(),
        }
    }

    fn field(column: Uuid) -> FieldUse {
        FieldUse {
            column,
            required: false,
            hidden: false,
            default: None,
            read_only: false,
            indexed: false,
            unique: false,
        }
    }

    fn column(id: Uuid, name: &str) -> ColumnRecord {
        ColumnRecord {
            schema: 1,
            id,
            level: Level::Org,
            name: name.into(),
            description: String::new(),
            group: "General".into(),
            kind: ColumnKind::Text {
                multiline: false,
                max_length: 255,
            },
            created: stamp(),
            changed: None,
        }
    }

    fn base_type(id: Uuid, fields: Vec<FieldUse>, groups: Vec<GroupDef>) -> TypeRecord {
        TypeRecord {
            schema: 1,
            id,
            level: Level::Org,
            name: "Purchase order".into(),
            description: String::new(),
            parent: None,
            version: 1,
            fields,
            groups,
            changes: Vec::new(),
            created: stamp(),
            changed: None,
        }
    }

    fn nested_group(depth: usize) -> GroupDef {
        let mut group = GroupDef {
            id: Uuid::new_v4(),
            name: "Depth 1".into(),
            repeating: true,
            fields: Vec::new(),
            groups: Vec::new(),
        };
        for level in 2..=depth {
            group = GroupDef {
                id: Uuid::new_v4(),
                name: format!("Depth {level}"),
                repeating: true,
                fields: Vec::new(),
                groups: vec![group],
            };
        }
        group
    }

    fn store() -> (tempfile::TempDir, RevisionStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = RevisionStore::open(&dir.path().join("lib.git")).unwrap();
        (dir, store)
    }

    #[test]
    fn schema_round_trips() {
        let (_dir, store) = store();
        let first = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let second = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let inner = GroupDef {
            id: Uuid::new_v4(),
            name: "Serial numbers".into(),
            repeating: true,
            fields: vec![field(second)],
            groups: Vec::new(),
        };
        let outer = GroupDef {
            id: Uuid::new_v4(),
            name: "Lines".into(),
            repeating: true,
            fields: vec![field(first)],
            groups: vec![inner],
        };
        let columns = [column(first, "Product"), column(second, "Serial")];
        let types = [base_type(Uuid::new_v4(), Vec::new(), vec![outer])];
        let revision = store
            .write_schema(&SchemaChange {
                author: &ann(),
                message: "Add purchase orders",
                expected_tip: None,
                columns: &columns,
                types: &types,
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        assert_eq!(store.schema_tip().unwrap(), Some(revision));
        assert_eq!(
            store.read_schema().unwrap(),
            (columns.to_vec(), types.to_vec())
        );
    }

    #[test]
    fn tolerant_schema_read_reports_one_bad_record_and_keeps_the_others() {
        let (_dir, store) = store();
        let bad = Uuid::new_v4();
        let good = Uuid::new_v4();
        let columns = [column(bad, "Bad later"), column(good, "Good")];
        let first = store
            .write_schema(&SchemaChange {
                author: &ann(),
                message: "Add columns",
                expected_tip: None,
                columns: &columns,
                types: &[],
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let repo = store.repo().unwrap();
        let parent = repo.find_commit(first.to_oid().unwrap()).unwrap();
        let corrupt = repo.write_blob(b"not json\n").unwrap().detach();
        commit_on_ref(
            &repo,
            Some(&parent),
            &ann(),
            "Corrupt one column",
            SCHEMA_REF,
            |editor| {
                editor.upsert(column_path(bad), EntryKind::Blob, corrupt)?;
                Ok(())
            },
        )
        .unwrap();

        let snapshot = store.read_schema_for_reconcile().unwrap();

        assert_eq!(
            snapshot
                .columns
                .iter()
                .map(|column| column.id)
                .collect::<Vec<_>>(),
            vec![good]
        );
        assert!(snapshot.types.is_empty());
        assert_eq!(snapshot.failures.len(), 1);
        assert_eq!(snapshot.failures[0].kind, SchemaDefinitionKind::Column);
        assert_eq!(snapshot.failures[0].id, Some(bad));
    }

    #[test]
    fn schema_commits_on_its_own_ref() {
        let (_dir, store) = store();
        let repo = store.repo().unwrap();
        let main_before = ref_target(&repo, MAIN).unwrap();
        let author = ann();
        let first_columns = [column(Uuid::new_v4(), "First")];
        let first = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "First",
                expected_tip: None,
                columns: &first_columns,
                types: &[],
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let second_columns = [column(Uuid::new_v4(), "Second")];
        let second = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Second",
                expected_tip: Some(&first),
                columns: &second_columns,
                types: &[],
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let repo = store.repo().unwrap();
        assert_eq!(ref_target(&repo, MAIN).unwrap(), main_before);
        assert_eq!(store.schema_tip().unwrap(), Some(second.clone()));
        let commit = repo.find_commit(second.to_oid().unwrap()).unwrap();
        assert_eq!(
            commit.parent_ids().next().unwrap().detach(),
            first.to_oid().unwrap()
        );
    }

    #[test]
    fn removed_schema_records_can_be_recreated_at_version_one() {
        let (_dir, store) = store();
        let author = ann();
        let column_id = Uuid::new_v4();
        let type_id = Uuid::new_v4();
        let columns = [column(column_id, "Supplier")];
        let types = [base_type(type_id, vec![field(column_id)], Vec::new())];
        let created = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Create definitions",
                expected_tip: None,
                columns: &columns,
                types: &types,
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();

        let removed = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Take back definitions",
                expected_tip: Some(&created),
                columns: &[],
                types: &[],
                removed_columns: &[column_id],
                removed_types: &[type_id],
            })
            .unwrap();
        assert_eq!(store.read_schema().unwrap(), (Vec::new(), Vec::new()));

        let recreated = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Create definitions again",
                expected_tip: Some(&removed),
                columns: &columns,
                types: &types,
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        assert_eq!(store.schema_tip().unwrap(), Some(recreated));
        assert_eq!(
            store.read_schema().unwrap(),
            (columns.to_vec(), types.to_vec())
        );
        assert_eq!(store.read_schema().unwrap().1[0].version, 1);
    }

    #[test]
    fn record_is_sharded_two_space_json() {
        let (_dir, store) = store();
        let id = Uuid::parse_str("ab111111-1111-4111-8111-111111111111").unwrap();
        let columns = [column(id, "Title")];
        store
            .write_schema(&SchemaChange {
                author: &ann(),
                message: "Column",
                expected_tip: None,
                columns: &columns,
                types: &[],
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let repo = store.repo().unwrap();
        let tip = ref_target(&repo, SCHEMA_REF).unwrap().unwrap();
        let commit = repo.find_commit(tip).unwrap();
        let bytes =
            crate::store::read_blob(&commit.tree().unwrap(), &format!("columns/ab/{id}.json"))
                .unwrap()
                .unwrap();
        assert!(bytes.ends_with(b"\n"));
        assert!(
            String::from_utf8(bytes)
                .unwrap()
                .lines()
                .nth(1)
                .unwrap()
                .starts_with("  ")
        );
    }

    #[test]
    fn problem_refuses_bad_records() {
        let (_dir, store) = store();
        let author = ann();
        let mut bad_schema = column(Uuid::new_v4(), "Bad schema");
        bad_schema.schema = 2;
        let mut both = base_type(
            Uuid::new_v4(),
            Vec::new(),
            vec![GroupDef {
                id: Uuid::new_v4(),
                name: "Group".into(),
                repeating: false,
                fields: Vec::new(),
                groups: Vec::new(),
            }],
        );
        both.changes.push(TypeChange::Remove { id: Uuid::new_v4() });
        let mut base_with_parent = base_type(
            Uuid::new_v4(),
            Vec::new(),
            vec![GroupDef {
                id: Uuid::new_v4(),
                name: "Base group".into(),
                repeating: false,
                fields: Vec::new(),
                groups: Vec::new(),
            }],
        );
        base_with_parent.parent = Some(Uuid::new_v4());
        let mut currency = column(Uuid::new_v4(), "Currency");
        currency.kind = ColumnKind::Currency {
            code: "USD".into(),
            decimals: 5,
        };
        let too_deep = base_type(Uuid::new_v4(), Vec::new(), vec![nested_group(6)]);
        let cases = [
            (vec![bad_schema], Vec::new(), "unknown schema 2"),
            (Vec::new(), vec![both], "a base type has derived changes"),
            (
                Vec::new(),
                vec![base_with_parent],
                "a derived type has base fields or groups",
            ),
            (
                vec![currency],
                Vec::new(),
                "invalid currency settings \"USD\", 5 decimals",
            ),
            (Vec::new(), vec![too_deep], "groups nested more than 5 deep"),
        ];
        for (columns, types, expected) in cases {
            let result = store.write_schema(&SchemaChange {
                author: &author,
                message: "Bad",
                expected_tip: None,
                columns: &columns,
                types: &types,
                removed_columns: &[],
                removed_types: &[],
            });
            match result {
                Err(CheckpointError::InvalidSchemaChange(reason)) => {
                    assert_eq!(reason, expected);
                }
                other => panic!("expected InvalidSchemaChange({expected:?}), got {other:?}"),
            }
        }
    }

    #[test]
    fn derived_type_without_changes_is_valid() {
        let mut derived = base_type(Uuid::new_v4(), Vec::new(), Vec::new());
        derived.parent = Some(Uuid::new_v4());

        assert_eq!(derived.validate(), Ok(()));
    }

    #[test]
    fn currency_with_more_than_four_decimals_is_invalid() {
        let mut currency = column(Uuid::new_v4(), "Currency");
        currency.kind = ColumnKind::Currency {
            code: "USD".into(),
            decimals: 5,
        };

        assert_eq!(
            currency.validate(),
            Err("invalid currency settings \"USD\", 5 decimals".into())
        );
    }

    #[test]
    fn currency_code_is_exactly_three_ascii_capitals() {
        for code in ["US", "usd", "US1", "EURO", "\u{20ac}EU"] {
            let mut currency = column(Uuid::new_v4(), "Currency");
            currency.kind = ColumnKind::Currency {
                code: code.into(),
                decimals: 2,
            };
            assert_eq!(
                currency.validate(),
                Err(format!("invalid currency settings {code:?}, 2 decimals"))
            );
        }
        let mut currency = column(Uuid::new_v4(), "Currency");
        currency.kind = ColumnKind::Currency {
            code: "USD".into(),
            decimals: 2,
        };
        assert_eq!(currency.validate(), Ok(()));
    }

    #[test]
    fn group_depth_boundary_is_five() {
        let (_dir, store) = store();
        let author = ann();
        let five = [base_type(Uuid::new_v4(), Vec::new(), vec![nested_group(5)])];
        let tip = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Five levels",
                expected_tip: None,
                columns: &[],
                types: &five,
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let six = [base_type(Uuid::new_v4(), Vec::new(), vec![nested_group(6)])];
        let result = store.write_schema(&SchemaChange {
            author: &author,
            message: "Six levels",
            expected_tip: Some(&tip),
            columns: &[],
            types: &six,
            removed_columns: &[],
            removed_types: &[],
        });
        assert!(matches!(
            result,
            Err(CheckpointError::InvalidSchemaChange(ref reason))
                if reason == "groups nested more than 5 deep"
        ));
    }

    #[test]
    fn field_count_boundary_is_two_hundred() {
        let (_dir, store) = store();
        let author = ann();
        let two_hundred = [base_type(
            Uuid::new_v4(),
            (0..200).map(|_| field(Uuid::new_v4())).collect(),
            Vec::new(),
        )];
        let tip = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Two hundred fields",
                expected_tip: None,
                columns: &[],
                types: &two_hundred,
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let two_hundred_and_one = [base_type(
            Uuid::new_v4(),
            (0..201).map(|_| field(Uuid::new_v4())).collect(),
            Vec::new(),
        )];
        let result = store.write_schema(&SchemaChange {
            author: &author,
            message: "Two hundred and one fields",
            expected_tip: Some(&tip),
            columns: &[],
            types: &two_hundred_and_one,
            removed_columns: &[],
            removed_types: &[],
        });
        assert!(matches!(
            result,
            Err(CheckpointError::InvalidSchemaChange(ref reason))
                if reason == "type has 201 fields, more than 200"
        ));
    }

    #[test]
    fn type_versions_start_at_one_and_rise_by_one() {
        let (_new_dir, new_store) = store();
        let author = ann();
        let mut new_at_two = base_type(Uuid::new_v4(), Vec::new(), Vec::new());
        new_at_two.version = 2;
        let result = new_store.write_schema(&SchemaChange {
            author: &author,
            message: "Start at two",
            expected_tip: None,
            columns: &[],
            types: &[new_at_two],
            removed_columns: &[],
            removed_types: &[],
        });
        assert!(matches!(
            result,
            Err(CheckpointError::InvalidSchemaChange(ref reason))
                if reason.contains("must have version 1")
        ));
        assert_eq!(new_store.schema_tip().unwrap(), None);

        let (_existing_dir, existing_store) = store();
        let id = Uuid::new_v4();
        let first = [base_type(id, Vec::new(), Vec::new())];
        let tip = existing_store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Version one",
                expected_tip: None,
                columns: &[],
                types: &first,
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let mut second = base_type(id, Vec::new(), Vec::new());
        second.version = 2;
        let second_tip = existing_store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Version two",
                expected_tip: Some(&tip),
                columns: &[],
                types: &[second],
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let mut skipped = base_type(id, Vec::new(), Vec::new());
        skipped.version = 4;
        let result = existing_store.write_schema(&SchemaChange {
            author: &author,
            message: "Skip version three",
            expected_tip: Some(&second_tip),
            columns: &[],
            types: &[skipped],
            removed_columns: &[],
            removed_types: &[],
        });
        assert!(matches!(
            result,
            Err(CheckpointError::InvalidSchemaChange(ref reason))
                if reason.contains("must have version 3")
        ));
        assert_eq!(existing_store.schema_tip().unwrap(), Some(second_tip));
    }

    #[test]
    fn refused_schema_write_leaves_the_tip_unchanged() {
        let (_dir, store) = store();
        let author = ann();
        let columns = [column(Uuid::new_v4(), "Good")];
        let tip = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Good",
                expected_tip: None,
                columns: &columns,
                types: &[],
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let mut bad = column(Uuid::new_v4(), "Bad");
        bad.schema = 2;
        let result = store.write_schema(&SchemaChange {
            author: &author,
            message: "Bad",
            expected_tip: Some(&tip),
            columns: &[bad],
            types: &[],
            removed_columns: &[],
            removed_types: &[],
        });

        assert!(matches!(
            result,
            Err(CheckpointError::InvalidSchemaChange(ref reason))
                if reason == "unknown schema 2"
        ));
        assert_eq!(store.schema_tip().unwrap(), Some(tip));
    }

    #[test]
    fn stale_schema_write_is_refused() {
        let (_dir, store) = store();
        let author = ann();
        let first_columns = [column(Uuid::new_v4(), "First")];
        let first = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "First",
                expected_tip: None,
                columns: &first_columns,
                types: &[],
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let second_columns = [column(Uuid::new_v4(), "Second")];
        let second = store
            .write_schema(&SchemaChange {
                author: &author,
                message: "Second",
                expected_tip: Some(&first),
                columns: &second_columns,
                types: &[],
                removed_columns: &[],
                removed_types: &[],
            })
            .unwrap();
        let stale_columns = [column(Uuid::new_v4(), "Stale")];
        let result = store.write_schema(&SchemaChange {
            author: &author,
            message: "Stale",
            expected_tip: Some(&first),
            columns: &stale_columns,
            types: &[],
            removed_columns: &[],
            removed_types: &[],
        });

        assert!(
            matches!(result, Err(CheckpointError::Stale { current: Some(ref id) }) if id == &second)
        );
        assert_eq!(store.schema_tip().unwrap(), Some(second));
        assert!(
            store
                .read_schema()
                .unwrap()
                .0
                .iter()
                .all(|record| record.id != stale_columns[0].id)
        );
    }
}
