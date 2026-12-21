//! Documents. Access to a document is access to its node of the content tree.

use collab_core::ids::{DocId, UserId};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::accounts::User;
use crate::tree::validate_node_name;
use crate::{Access, Db, DbError, Perms, Principal, RoleRef};

pub(crate) const UNIQUE_VIOLATION: &str = "23505";

/// The editor that opens a document. `Text` is the built-in plain-text editor; every other
/// editor works on a file whose bytes ShareCraft never interprets. `Other` is a file no editor
/// opens: it is shown as a preview or downloaded, and gets new versions only by upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Editor {
    Text,
    GridCraft,
    WordCraft,
    PdfCraft,
    SolidCraft,
    Other,
}

impl Editor {
    /// Every editor, `Other` included.
    pub const ALL: [Editor; 6] = [
        Editor::Text,
        Editor::GridCraft,
        Editor::WordCraft,
        Editor::PdfCraft,
        Editor::SolidCraft,
        Editor::Other,
    ];

    /// The lower-case id, as stored and as written in JSON.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Editor::Text => "text",
            Editor::GridCraft => "gridcraft",
            Editor::WordCraft => "wordcraft",
            Editor::PdfCraft => "pdfcraft",
            Editor::SolidCraft => "solidcraft",
            Editor::Other => "other",
        }
    }

    /// The editor with this id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Editor> {
        Editor::ALL.into_iter().find(|editor| editor.id() == id)
    }

    /// The file extension (with its dot) of the files this editor opens; `None` for `Text` and
    /// `Other`.
    #[must_use]
    pub fn native_extension(self) -> Option<&'static str> {
        match self {
            Editor::Text | Editor::Other => None,
            Editor::GridCraft => Some(".xlsx"),
            Editor::WordCraft => Some(".docx"),
            Editor::PdfCraft => Some(".pdf"),
            Editor::SolidCraft => Some(".solidcraft.json"),
        }
    }

    /// Every file extension (with its dot) this editor opens, the native one first; empty for
    /// `Text` and `Other`. SolidCraft also opens the files its desktop app saves: `.sc`,
    /// `.scprt` and `.scasm`, the same design file under three labels.
    #[must_use]
    pub fn opens_extensions(self) -> &'static [&'static str] {
        match self {
            Editor::Text | Editor::Other => &[],
            Editor::GridCraft => &[".xlsx"],
            Editor::WordCraft => &[".docx"],
            Editor::PdfCraft => &[".pdf"],
            Editor::SolidCraft => &[".solidcraft.json", ".sc", ".scprt", ".scasm"],
        }
    }

    /// The editor that opens a file named `name` (one of its [`opens_extensions`] ends the
    /// name), ignoring ASCII case; `Other` for every other name, with any extension or none.
    /// Never `Text`.
    ///
    /// [`opens_extensions`]: Editor::opens_extensions
    #[must_use]
    pub fn for_file_name(name: &str) -> Editor {
        Editor::ALL
            .into_iter()
            .find(|editor| editor.extension_of(name).is_some())
            .unwrap_or(Editor::Other)
    }

    /// The length of the extension of this editor that ends `name`, ignoring ASCII case.
    #[must_use]
    pub fn extension_of(self, name: &str) -> Option<usize> {
        self.opens_extensions()
            .iter()
            .find(|ext| ends_with(name, ext))
            .map(|ext| ext.len())
    }

    /// Whether the document is a file ShareCraft keeps without interpreting: every editor but
    /// `Text`, `Other` included.
    #[must_use]
    pub fn is_file(self) -> bool {
        self != Editor::Text
    }

    /// Whether an editor of its own opens the file in a file session: every file but `Other`.
    #[must_use]
    pub fn opens_in_editor(self) -> bool {
        self.is_file() && self != Editor::Other
    }
}

/// Whether `name` ends with `suffix`, ignoring ASCII case.
fn ends_with(name: &str, suffix: &str) -> bool {
    name.len()
        .checked_sub(suffix.len())
        .and_then(|start| name.get(start..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solidcraft_opens_the_desktop_design_kinds() {
        for name in [
            "Bracket.sc",
            "Bracket.SCPRT",
            "Bracket.scasm",
            "x.solidcraft.json",
        ] {
            assert_eq!(Editor::for_file_name(name), Editor::SolidCraft, "{name}");
        }
        assert_eq!(Editor::for_file_name("Bracket.scx"), Editor::Other);
        assert_eq!(Editor::for_file_name("sc"), Editor::Other);
    }

    #[test]
    fn new_designs_keep_the_json_extension_and_names_may_use_any_kind() {
        assert_eq!(
            Editor::SolidCraft.native_extension(),
            Some(".solidcraft.json")
        );
        assert_eq!(Editor::GridCraft.opens_extensions(), &[".xlsx"]);
        assert!(Editor::Text.opens_extensions().is_empty());
        assert!(Editor::Other.opens_extensions().is_empty());
        for name in ["a.sc", "a.scprt", "a.scasm", "a.solidcraft.json"] {
            assert!(validate_document_name(name, Editor::SolidCraft).is_ok());
            assert_eq!(
                validate_document_name(name, Editor::Other),
                Err(AccessError::WrongExtension)
            );
        }
        // A name that is only an extension names nothing.
        assert_eq!(
            validate_document_name(".sc", Editor::SolidCraft),
            Err(AccessError::WrongExtension)
        );
    }
}

/// A document's record. The content lives in Git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub id: DocId,
    pub name: String,
    pub editor: Editor,
    pub created_by: Option<UserId>,
    /// The current Git revision; `None` until first saved.
    pub revision: Option<String>,
    pub revised_at: Option<OffsetDateTime>,
}

/// One person's assignment on a scope: the role it gives them and that role's permissions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub user: User,
    pub role: RoleRef,
    pub perms: Perms,
}

/// Why a document or access change failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AccessError {
    /// No such document, or the caller has no access to it; deliberately not distinguished.
    #[error("no such document")]
    NotFound,
    #[error("no such account")]
    NoSuchUser,
    #[error("no such group")]
    NoSuchGroup,
    #[error("no such role")]
    NoSuchRole,
    #[error("you may not do that")]
    Forbidden,
    /// The node's site is archived: it is read-only for everyone until it is reactivated.
    #[error("this site is archived")]
    Archived,
    /// Deleting a folder needs `delete` on every place below it with permissions of its own.
    #[error("you may not delete something inside that folder")]
    ForbiddenBelow,
    /// Every scope keeps at least one assignment whose role includes `manage_access`.
    #[error("this would leave nobody who can manage access here")]
    LastManager,
    /// Nobody gives anyone more permissions than they hold there themselves.
    #[error("that role has permissions you do not have here")]
    BeyondYourAccess,
    #[error("that role is still assigned")]
    RoleInUse,
    #[error("a built-in role cannot be changed or deleted")]
    BuiltinRole,
    #[error("that group is still assigned")]
    GroupInUse,
    /// A site's groups belong to it: they cannot be deleted or renamed.
    #[error("a site's groups cannot be deleted")]
    SiteGroup,
    /// A sharing link's hidden group is changed only by the link code.
    #[error("that group belongs to a sharing link")]
    LinkGroup,
    /// A link never makes anyone a manager: its role may not include `manage_access` or
    /// `manage_site`.
    #[error("a link's role may not manage access or the site")]
    LinkRoleTooHigh,
    /// Anyone links are switched off for the organisation.
    #[error("anyone links are switched off")]
    AnyoneLinksOff,
    /// An anyone link must expire.
    #[error("an anyone link needs an expiry")]
    ExpiryRequired,
    /// An anyone link may not last longer than the organisation allows.
    #[error("that expiry is further away than allowed")]
    ExpiryTooLong,
    /// A link's expiry must be in the future.
    #[error("that expiry has already passed")]
    ExpiryInPast,
    /// The access request was decided already, by someone else or because its item was
    /// deleted.
    #[error("that request has already been decided")]
    AlreadyDecided,
    /// Approving would give the requester nothing: their access already covers the role, or
    /// the role would replace an assignment of theirs that gives more. Approval never
    /// downgrades anyone.
    #[error("they already have that access")]
    AlreadyHas,
    /// A reply to an access request is at most 500 characters.
    #[error("that message is too long")]
    MessageTooLong,
    /// An unknown setting, or a value of the wrong type or out of range for it.
    #[error("that is not a valid setting")]
    InvalidSetting,
    #[error("that is not a valid document name")]
    InvalidName,
    /// Not a well-formed language tag (see [`crate::validate_language`]).
    #[error("that is not a language tag")]
    InvalidLanguage,
    /// Not a time zone the time zone database knows (see [`crate::validate_time_zone`]).
    #[error("that is not a known time zone")]
    InvalidTimeZone,
    /// A navigation that breaks a rule of [`crate::Db::validate_navigation`].
    #[error("that navigation is not allowed")]
    InvalidNavigation,
    /// A template or template package that breaks a rule; the reason is a short code such as
    /// `too_deep` (see [`crate::validate_template_body`]).
    #[error("that template is not acceptable: {0}")]
    InvalidTemplate(&'static str),
    /// A library's settings that break a rule; the reason is a short code such as
    /// `invalid_extension` (see [`crate::validate_library_settings`]).
    #[error("those library settings are not acceptable: {0}")]
    InvalidLibrarySettings(&'static str),
    /// The library's folders are off: no new folder may be made in it, nor a folder moved or
    /// copied into it.
    #[error("this library does not take folders")]
    FoldersOff,
    /// An editor's file must keep its editor's extension; a file no editor opens may not take
    /// an editor's extension.
    #[error("the name of this kind of document must end with its file extension")]
    WrongExtension,
    /// The file's type is blocked by the organisation, or not allowed by the library it is in
    /// or going into (see [`crate::check_name`]).
    #[error("files of type {0:?} are not allowed there")]
    BlockedFileType(crate::FileType),
    /// The file is larger than its library takes; the library's limit in bytes (see
    /// [`crate::check_size`]).
    #[error("that file is larger than the {0} bytes allowed there")]
    FileTooLarge(u64),
    /// The content is held by the malware scanner (waiting, failed, too large or infected), so
    /// its bytes are not handed out or copied; its scan state.
    #[error("that file is held by the malware scanner ({0})")]
    Held(crate::ScanState),
    /// Not an ICAP scanner address (`icap://host[:port]/service`, no password).
    #[error("that is not a scanner address")]
    InvalidScannerUrl,
    /// A library is connected to a source only while it is empty.
    #[error("that library is not empty")]
    LibraryNotEmpty,
    /// The library is connected to a source already.
    #[error("that library is already connected to a source")]
    SourceExists,
    /// An organisation-wide list (Microsoft 365 tenants, approved SharePoint libraries) is full:
    /// the most it takes.
    #[error("there are already {0} of those")]
    TooMany(usize),
    /// The thing is used by another, which must go first.
    #[error("that is still in use")]
    InUse,
    /// Another library uses the same or an overlapping file-share location.
    #[error("that file-share location is already in use")]
    ShareLocationInUse,
    /// The S3 endpoint named is not (or no longer) approved by an administrator.
    #[error("that S3 endpoint is not approved")]
    S3EndpointNotApproved,
    /// The library is read-only: nothing is staged for its store.
    #[error("this library is read-only")]
    LibraryReadOnly,
    /// Changes accepted for a connected library's store are not yet written there.
    #[error("changes to this library are still being saved")]
    WritesPending,
    #[error("a document with that id already exists")]
    Exists,
    #[error("something with that name is already in that place")]
    NameTaken,
    #[error("that kind of item cannot go there")]
    WrongPlace,
    #[error("an item cannot be moved into itself")]
    IntoItself,
    /// An item in the recycle bin is in a folder that is in the bin too, and the person may
    /// not restore that folder.
    #[error("a folder above that item is in the recycle bin")]
    ParentInBin,
    #[error("a site cannot do that")]
    IsSite,
    /// The site is deleted: only restoring and purging it are possible.
    #[error("that site is deleted")]
    SiteDeleted,
    /// The site is not deleted, so it cannot be restored or purged.
    #[error("that site is not deleted")]
    NotDeleted,
    /// The site is not a hub, so it cannot be joined or unregistered.
    #[error("that site is not a hub")]
    NotAHub,
    /// A hub cannot join a hub, and a site that joined a hub cannot become one: hubs are one
    /// level deep.
    #[error("a hub cannot join a hub")]
    IsHub,
    /// The site has no room left under its storage quota for what would be stored.
    #[error("the site's storage quota would be exceeded")]
    QuotaExceeded,
    /// A brand image's content is no longer in the content store: it was erased after the
    /// image was chosen.
    #[error("that image is no longer stored")]
    ImageGone,
    /// The tree in PostgreSQL no longer matches Git and could not be repaired yet; tree changes
    /// wait until it is.
    #[error("the content tree is being repaired; try again shortly")]
    OutOfStep,
    /// The database failed before a tree change was judged (see [`crate::NodeChange`]):
    /// nothing was written, and the change was not found to be allowed.
    #[error("the change could not be judged: {0}")]
    Unjudged(DbError),
    /// COMMIT failed, so whether PostgreSQL applied the transaction is not known.
    #[error("the database commit outcome is unknown: {0}")]
    CommitOutcomeUnknown(DbError),
    #[error(transparent)]
    Db(#[from] DbError),
}

impl From<sqlx::Error> for AccessError {
    fn from(e: sqlx::Error) -> Self {
        AccessError::Db(e.into())
    }
}

/// Checks a document's name: the rule for every node's name (see [`validate_node_name`]); for
/// an editor's file, its editor's extension with something before it; for a file no editor
/// opens, no editor's extension. Returns the trimmed name. File policies are checked apart
/// (see [`crate::check_name`]).
pub fn validate_document_name(name: &str, editor: Editor) -> Result<&str, AccessError> {
    let name = validate_node_name(name)?;
    check_extension(name, editor)?;
    Ok(name)
}

/// An editor's file's name must be the editor's extension with something before it; a file no
/// editor opens may not end with an editor's extension.
fn check_extension(name: &str, editor: Editor) -> Result<(), AccessError> {
    match editor.extension_of(name) {
        Some(len) if name.len() > len => Ok(()),
        Some(_) => Err(AccessError::WrongExtension),
        None if editor.is_file() && editor != Editor::Other => Err(AccessError::WrongExtension),
        None if editor == Editor::Other && Editor::for_file_name(name) != Editor::Other => {
            Err(AccessError::WrongExtension)
        }
        None => Ok(()),
    }
}

pub(crate) fn parse_editor(text: &str) -> Result<Editor, sqlx::Error> {
    Editor::from_id(text)
        .ok_or_else(|| sqlx::Error::Decode(format!("unknown editor {text:?}").into()))
}

pub(crate) fn document_from_row(row: &PgRow) -> Result<Document, sqlx::Error> {
    Ok(Document {
        id: DocId(row.try_get("id")?),
        name: row.try_get("name")?,
        editor: parse_editor(&row.try_get::<String, _>("editor")?)?,
        created_by: row.try_get::<Option<Uuid>, _>("created_by")?.map(UserId),
        revision: row.try_get("revision")?,
        revised_at: row.try_get("revised_at")?,
    })
}

impl Db {
    /// Records a document with no node, for tests only: the server makes documents through the
    /// content tree, which records the node and the document together. It has no access of
    /// its own: it takes its access from the node it is placed at in the tree, once placed.
    #[cfg(feature = "test-support")]
    pub async fn create_document(
        &self,
        actor: UserId,
        id: DocId,
        name: &str,
        editor: Editor,
    ) -> Result<Document, AccessError> {
        use crate::events::{NewEvent, record};
        use serde_json::json;

        let name = validate_document_name(name, editor)?;
        let mut tx = self.pool().begin().await?;
        let disabled: Option<bool> =
            sqlx::query_scalar("select disabled_at is not null from users where id = $1")
                .bind(actor.0)
                .fetch_optional(&mut *tx)
                .await?;
        match disabled {
            None => return Err(AccessError::NoSuchUser),
            Some(true) => return Err(AccessError::Forbidden),
            Some(false) => {}
        }
        let inserted = sqlx::query(
            "insert into documents (id, name, editor, created_by) values ($1, $2, $3, $4) \
             returning id, name, editor, created_by, revision, revised_at",
        )
        .bind(id.0)
        .bind(name)
        .bind(editor.id())
        .bind(actor.0)
        .fetch_one(&mut *tx)
        .await;
        let row = match inserted {
            Ok(row) => row,
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some(UNIQUE_VIOLATION) => {
                return Err(AccessError::Exists);
            }
            Err(e) => return Err(e.into()),
        };
        let document = document_from_row(&row)?;
        record(
            &mut tx,
            NewEvent {
                kind: "document.created",
                actor: Some(actor),
                subject: None,
                document: Some(id),
                node: Some(id.into()),
                detail: json!({ "name": name, "editor": editor.id() }),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(document)
    }

    /// The document with this id, whoever may see it. Callers check `doc_access` first.
    pub async fn document(&self, id: DocId) -> Result<Option<Document>, DbError> {
        let row = sqlx::query(
            "select id, name, editor, created_by, revision, revised_at from documents where id = $1",
        )
        .bind(id.0)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.as_ref().map(document_from_row).transpose()?)
    }

    /// What `user` may do with `doc`: [`Db::effective_access`] on the document's node. `None`
    /// for a document not yet placed in the tree.
    pub async fn doc_access(&self, user: UserId, doc: DocId) -> Result<Option<Access>, DbError> {
        self.effective_access(user, doc.into()).await
    }

    /// Who has been granted access to `doc`: the assignments on the scope that decides it.
    /// `actor` must manage access to it.
    pub async fn grants(&self, actor: UserId, doc: DocId) -> Result<Vec<Grant>, AccessError> {
        Ok(self.access(actor, doc.into()).await?.grants)
    }

    /// [`Db::set_node_access`] on the document's node.
    pub async fn set_access(
        &self,
        actor: UserId,
        doc: DocId,
        principal: Principal,
        role: Option<&str>,
    ) -> Result<(Option<RoleRef>, Option<RoleRef>), AccessError> {
        self.set_node_access(actor, doc.into(), principal, role)
            .await
    }
}
