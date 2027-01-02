//! A file document's bytes over HTTP: download, save, and upload as a new document.
//!
//! ShareCraft never interprets these bytes. A download is always an attachment of type
//! `application/octet-stream`, behind headers that keep a browser from rendering it, and may
//! ask for one byte range. The page's editor reads the same bytes behind the same headers but
//! without `Content-Disposition`, so that a download manager does not take its read over. A
//! preview is the same bytes shown in the page, only for the safe types of
//! [`crate::previews`] and as the type their extension fixes, behind the same headers; a
//! thumbnail is a PNG the server makes from an image. A save goes to the document's file session and nowhere else; an
//! upload creates a document and its first revision, which nobody can have open yet.
//!
//! A live room's pictures ([`put_live_media`], [`live_media`]) are apart from the files: kept
//! in the database by their SHA-256 and served only as attachments.
//!
//! No file is ever held in memory: a save or an upload streams its body into the content store
//! while hashing it, and hands on only a reference to the stored content; a download streams
//! from the content store.

use std::fmt::Write as _;
use std::io::{Seek, SeekFrom};
use std::str::FromStr;
use std::sync::Arc;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, Request, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, RANGE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use collab_core::ids::{DocId, NodeId, Seq};
use futures_util::{Stream, StreamExt};
use records::{
    AccessError, Editor, LiveMediaPut, NameConflict, Origin, QuotaError, Reservation, SourceKind,
    User,
};
use revisions::{
    Author, BlobRef, Checkpoint, CheckpointError, Content, Outcome, RevisionId, Stored,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::uploads::{
    Named, add_renamed, clean_upload_name, conflict_choice, settle_name, store_version,
};
use super::{ApiError, JsonBody, parse_id, to_completion};
use crate::auth::RoomCaller;
use crate::blobs::{BodyError, Held, release, write_claimed};
use crate::checkpoint::Checkpointer;
use crate::external::{ExternalError, Ready};
use crate::file_room::SaveReply;
use crate::live_room::{LiveCheckpointReply, LiveCommand, MAX_SESSION_DATA_BYTES};
use crate::previews::{self, PreviewKind, PreviewType, ThumbError};
use crate::projection::record_first;
use crate::room::credited_name;
use crate::s3_source::nameable_segment;
use crate::s3_write::object_key;
use crate::scan::require_available;
use crate::source_write::{Place, Store, create_staged, staged_path, writable_place, write_limit};
use crate::tree;
use crate::ws::{RoomKind, room_kind_of};
use crate::{AppState, auth::Signed};

/// The request header carrying the seat token. It is never logged, stored or echoed.
const SEAT_HEADER: &str = "x-sharecraft-seat";
/// The response header naming the revision a download holds.
const REVISION_HEADER: &str = "x-sharecraft-revision";
/// The response header saying the stored file is behind live entries.
const LIVE_BEHIND_HEADER: &str = "x-sharecraft-live-behind";
/// The live-base response headers carrying the stamp of the entry at the base's position: its
/// time in Unix milliseconds and its seed.
const LIVE_AT_MS_HEADER: &str = "x-sharecraft-live-at-ms";
const LIVE_SEED_HEADER: &str = "x-sharecraft-live-seed";
/// The most bytes of one live picture.
const MAX_LIVE_PICTURE_BYTES: usize = 32 * 1024 * 1024;
/// The types a live picture may have, each with the usual other spellings.
const LIVE_PICTURE_TYPES: [&str; 11] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/bmp",
    "image/tiff",
    "image/webp",
    "image/emf",
    "image/x-emf",
    "image/wmf",
    "image/x-wmf",
    "image/svg+xml",
];
/// The type a PdfCraft document's live stream data (fonts, images, other streams) is kept as.
const LIVE_PDF_DATA_TYPE: &str = "application/octet-stream";
/// A PDF may keep this many times its current file's size in live media, when that is more
/// than [`records::MAX_LIVE_MEDIA_BYTES`]: its streams are the file's bulk.
const LIVE_PDF_MEDIA_PER_BYTE: u64 = 4;
/// How many times a kept-both upload picks its name again when it is taken meanwhile.
const NAME_ATTEMPTS: usize = 5;
/// How much of a file a download reads and sends at a time.
const DOWNLOAD_CHUNK: usize = 64 * 1024;

/// Query of `GET /api/docs/{id}/content`.
#[derive(Deserialize)]
pub(crate) struct DownloadQuery {
    revision: Option<String>,
    /// `editor` when the page's editor reads the bytes (see [`EDITOR_READ`]); any other value
    /// is refused.
    #[serde(rename = "for")]
    reader: Option<Reader>,
}

/// Who reads a file's bytes, when not a person downloading them.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Reader {
    /// The editor in the document's page.
    Editor,
}

/// Query of `GET /api/docs/{id}/live-base`.
#[derive(Deserialize)]
pub(crate) struct LiveBaseQuery {
    at: u64,
}

/// Query of `PUT /api/docs/{id}/content`.
#[derive(Deserialize)]
pub(crate) struct SaveQuery {
    base: Option<String>,
}

/// Query of `PUT /api/docs/{id}/live-checkpoint`.
#[derive(Deserialize)]
pub(crate) struct LiveCheckpointQuery {
    ticket: Uuid,
    at: u64,
    base: Option<String>,
}

/// Body of `POST /api/docs/{id}/live-checkpoint/hash`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LiveHashBody {
    ticket: Uuid,
    at: u64,
    /// The SHA-256 of the checkpoint file bytes the verifier wrote: 64 lowercase hexadecimal
    /// digits.
    sha256: String,
    /// The SHA-256 of the session (identity) data the verifier would upload with those bytes,
    /// in the same form. Required: a hash without it verifies nothing.
    session_sha256: String,
}

/// The request header giving how many leading body bytes are the editor's session data.
const SESSION_DATA_HEADER: &str = "x-sharecraft-session-data-length";

/// Query of `POST /api/docs/upload`.
#[derive(Deserialize)]
pub(crate) struct UploadQuery {
    /// The library or folder the new document goes into.
    parent: Option<String>,
    name: Option<String>,
    /// What to do if the name is taken there: `replace`, `keep_both` or `skip`.
    on_conflict: Option<String>,
}

/// A query that does not parse is a `400`.
pub(super) fn query_of<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    query.map(|Query(q)| q).map_err(|_| ApiError::BadRequest)
}

/// Runs `read` on the store without blocking the async workers.
pub(crate) async fn blocking<T: Send + 'static>(
    state: &AppState,
    read: impl FnOnce(&dyn Checkpointer) -> Result<T, CheckpointError> + Send + 'static,
) -> Result<T, ApiError> {
    let store = std::sync::Arc::clone(state.checkpointer());
    match tokio::task::spawn_blocking(move || read(&*store)).await {
        Ok(result) => result.map_err(|e| ApiError::unavailable(&e)),
        Err(e) => Err(ApiError::unavailable(&e)),
    }
}

/// A document's current bytes, wherever they are kept. An external answer owns its cache hold
/// until this value, or the response stream made from it, is dropped.
pub(crate) enum Current {
    Stored(Stored),
    External(Ready),
    None,
}

/// An external document materialised (see [`crate::external::materialise`]), else the current
/// stored revision.
pub(crate) async fn current_content(state: &AppState, doc: DocId) -> Result<Current, ApiError> {
    // A file of a connected library is what its store holds now (its queued write, else the
    // item), even when a live room keeps a Git history of it, as in a read-and-write SharePoint
    // library: SharePoint may have a newer version than the room's last checkpoint.
    match crate::external::materialise(state, NodeId(doc.0)).await {
        Ok(Some(ready)) => return Ok(Current::External(ready)),
        Ok(None) => {}
        Err(error) => {
            let kind = match state.db().external_item(NodeId(doc.0)).await {
                Ok(Some(item)) => item.kind,
                _ => SourceKind::Share,
            };
            return Err(external_error(error, kind));
        }
    }
    Ok(match blocking(state, move |store| store.load(doc)).await? {
        Some(stored) => Current::Stored(stored),
        None => Current::None,
    })
}

pub(crate) fn external_error(error: ExternalError, kind: SourceKind) -> ApiError {
    match error {
        ExternalError::Gone => ApiError::SourceUnavailable("gone", kind),
        ExternalError::Denied => ApiError::SourceUnavailable("denied", kind),
        ExternalError::Offline => ApiError::SourceUnavailable("offline", kind),
        ExternalError::Changing => ApiError::SourceUnavailable("changing", kind),
        ExternalError::TooLarge => ApiError::SourceUnavailable("too_large", kind),
        ExternalError::NotApproved => ApiError::SourceUnavailable("not_approved", kind),
        ExternalError::Busy => ApiError::Busy,
        ExternalError::Held(scan) => ApiError::Held(scan),
        ExternalError::Failed => ApiError::Unavailable,
        ExternalError::Archived => ApiError::SourceUnavailable("archived", kind),
        ExternalError::OverBudget => ApiError::SourceUnavailable("budget", kind),
        ExternalError::Locked => ApiError::SourceUnavailable("locked", kind),
        ExternalError::Flagged => ApiError::SourceUnavailable("flagged", kind),
    }
}

struct CurrentParts {
    revision: RevisionId,
    content: Content,
    held: Option<Held>,
}

impl Current {
    fn into_parts(self) -> Result<Option<CurrentParts>, ApiError> {
        match self {
            Current::Stored(stored) => Ok(Some(CurrentParts {
                revision: stored.revision,
                content: stored.content,
                held: None,
            })),
            Current::External(ready) => Ok(Some(CurrentParts {
                revision: RevisionId::from_str(&ready.revision)
                    .map_err(|_| ApiError::Unavailable)?,
                content: Content::Blob(ready.blob),
                held: Some(ready.held),
            })),
            Current::None => Ok(None),
        }
    }
}

/// Streams a request body into the content store and answers what it stored, held until the
/// caller is done with it. Refused with `413` past the largest file allowed (at once when the
/// body declares a larger length, otherwise as soon as more arrives; nothing is stored), and
/// `400` when the body cannot be read.
pub(super) async fn body_blob(state: &AppState, request: Request) -> Result<Held, ApiError> {
    let limit = state.config().max_file_bytes;
    let declared = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(ApiError::TooLarge);
    }
    match state.blobs().write_body(request.into_body(), limit).await {
        Ok(blob) => Ok(blob),
        Err(BodyError::TooLarge) => Err(ApiError::TooLarge),
        Err(BodyError::Broken) => Err(ApiError::BadRequest),
        Err(BodyError::Store(e)) => Err(ApiError::unavailable(&e)),
    }
}

/// Erases `held`, the body of a request refused after it was stored, unless something names it
/// (the same content saved by someone else, or by an earlier version) or another write holds
/// it. Nothing is erased while a flag says the content rows may be incomplete, as a version
/// could then name the content without a row; the sweeper deals with it after the rebuild.
/// Failures are logged.
pub(crate) async fn discard(state: &AppState, held: Held) {
    let blob = held.blob();
    // This request's own hold ends first; anyone else's keeps the content.
    drop(held);
    match state.db().blob_refs_flagged().await {
        Ok(false) => {}
        Ok(true) => return,
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return;
        }
    }
    if let Err(e) = state
        .blobs()
        .erase_if_unreferenced(state.db(), &blob.sha256)
        .await
    {
        eprintln!("sharecraft-server: cannot erase the content of a refused request: {e}");
    }
}

/// Reserves the bytes of `held`, stored for a request, against the quota of `site`: refused
/// with `507 quota_exceeded` when the site has no room for them, the content then erased
/// unless something else names it.
pub(super) async fn reserve_held(
    state: &AppState,
    site: NodeId,
    held: Held,
) -> Result<(Held, Reservation), ApiError> {
    reserve_held_with(state, site, held, 0).await
}

/// [`reserve_held`], with `extra` bytes stored alongside the content (a live checkpoint's
/// identity data) reserved with it.
async fn reserve_held_with(
    state: &AppState,
    site: NodeId,
    held: Held,
    extra: u64,
) -> Result<(Held, Reservation), ApiError> {
    match state
        .db()
        .reserve_bytes(site, held.blob().size.saturating_add(extra))
        .await
    {
        Ok(reservation) => Ok((held, reservation)),
        Err(e) => {
            discard(state, held).await;
            Err(match e {
                QuotaError::Exceeded => ApiError::QuotaExceeded,
                QuotaError::Db(e) => ApiError::unavailable(&e),
            })
        }
    }
}

/// Refuses with `507 quota_exceeded`, before the body is read, a request whose body cannot fit
/// in `site`: its declared `Content-Length`, or one byte when it declares none, beyond what the
/// site's quota leaves. The bytes are reserved once they are stored.
async fn room_for_body(
    state: &AppState,
    site: NodeId,
    headers: &HeaderMap,
) -> Result<(), ApiError> {
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(1);
    let usage = state
        .db()
        .site_usage(site)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if usage.has_room(declared) {
        Ok(())
    } else {
        Err(ApiError::QuotaExceeded)
    }
}

/// `reservation`, moved to the site `node` is in now, if it was moved to another site since the
/// bytes were reserved: `507 quota_exceeded` when that site has no room for them (the
/// reservation given back).
pub(super) async fn follow_node(
    state: &AppState,
    reservation: Reservation,
    node: NodeId,
) -> Result<Reservation, ApiError> {
    let site = match site_of(state, node).await {
        Ok(site) => site,
        Err(e) => {
            release(state.db(), reservation).await;
            return Err(e);
        }
    };
    if site == reservation.site() {
        return Ok(reservation);
    }
    let moved = state.db().reserve_bytes(site, reservation.bytes()).await;
    release(state.db(), reservation).await;
    moved.map_err(|e| match e {
        QuotaError::Exceeded => ApiError::QuotaExceeded,
        QuotaError::Db(e) => ApiError::unavailable(&e),
    })
}

/// The site `node` is in: `404` if there is no such node.
async fn site_of(state: &AppState, node: NodeId) -> Result<NodeId, ApiError> {
    Ok(state
        .db()
        .node(node)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?
        .site)
}

/// `GET /api/docs/{id}/content[?revision=<id>][&for=editor]`: the document's bytes, as its
/// current revision or the given one, or the one byte range asked for (see [`file_answer`];
/// with `for=editor`, as [`EDITOR_READ`] hands them out). `204` if the
/// document has no revision yet; `404` if the caller has no role on it or the revision is not
/// one of its own; `423 held {scan}` while the malware scanner holds that version's content.
/// A desktop editor (GridCraft, WordCraft or PdfCraft) reads it with its room pass, good for
/// this document only (see [`RoomCaller`]).
pub(crate) async fn download(
    State(state): State<AppState>,
    caller: RoomCaller,
    Path(id): Path<String>,
    query: Result<Query<DownloadQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let doc = DocId(parse_id(&id)?);
    caller.admits(doc)?;
    let db = state.db();
    db.doc_access(caller.user.id, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let document = db
        .document(doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let query = query_of(query)?;

    let current = match query.revision {
        Some(text) => {
            // Text that is not a revision id names nothing.
            let revision = RevisionId::from_str(&text).map_err(|_| ApiError::NotFound)?;
            // Git first (a live room loads its base from there), then a SharePoint version
            // History names, then a read-only library's version SharePoint lists now, and only
            // then the current revision: an older version never waits on, or is refused for,
            // the current file.
            match blocking(&state, move |store| store.load_at(doc, &revision)).await? {
                Some(stored) => Current::Stored(stored),
                None => match super::history::version_content(&state, doc, &text).await? {
                    Some(ready) => Current::External(ready),
                    None => match super::history::listed_version_content(&state, doc, &text).await?
                    {
                        Some(ready) => Current::External(ready),
                        None => match current_content(&state, doc).await? {
                            Current::External(ready) if ready.revision == text => {
                                Current::External(ready)
                            }
                            _ => return Err(ApiError::NotFound),
                        },
                    },
                },
            }
        }
        None => current_content(&state, doc).await?,
    };

    let delivery = match query.reader {
        Some(Reader::Editor) => EDITOR_READ,
        None => DOWNLOAD,
    };
    let mut answer = current_answer(
        &state,
        &document.name,
        current,
        headers.get(RANGE),
        delivery,
    )
    .await?;
    // Best effort: a failure here leaves the header out rather than failing the download.
    if crate::api::docs::live_behind_mark(db, doc)
        .await
        .is_some_and(|live| live.behind)
    {
        answer.headers_mut().insert(
            HeaderName::from_static(LIVE_BEHIND_HEADER),
            HeaderValue::from_static("1"),
        );
    }
    Ok(answer)
}

/// The download of `doc`'s current bytes for the sync interface: [`download`] after its access
/// checks (the caller has made them), with `X-Version` (the revision sent) and `X-Sha256` (the
/// checksum of the whole file, also for a byte range) added. A connected library's file is
/// read from its source as it is sent, and its errors are those of [`current_content`].
pub(crate) async fn sync_download(
    state: &AppState,
    doc: DocId,
    name: &str,
    range: Option<&HeaderValue>,
) -> Result<Response, ApiError> {
    let current = current_content(state, doc).await.map_err(|e| match e {
        // The sync interface names the reason alone: no sentence, no kind of source.
        ApiError::SourceUnavailable(reason, _) => ApiError::SyncUnavailable(reason),
        ApiError::Held(_) => ApiError::SyncUnavailable("held"),
        other => other,
    })?;
    let (version, sha256) = match &current {
        Current::Stored(stored) => (
            Some(stored.revision.to_string()),
            Some(match &stored.content {
                Content::Blob(blob) => blob.hex(),
                Content::Inline(bytes) => BlobRef::of(bytes).hex(),
            }),
        ),
        Current::External(ready) => (Some(ready.revision.clone()), Some(ready.blob.hex())),
        Current::None => (None, None),
    };
    let mut answer = file_answer(state, name, current, range).await?;
    for (header, value) in [("x-version", version), ("x-sha256", sha256)] {
        if let Some(value) = value {
            answer
                .headers_mut()
                .insert(HeaderName::from_static(header), header_value(&value)?);
        }
    }
    Ok(answer)
}

/// `GET /api/docs/{id}/live-base?at={seq}`: opaque identity data for the room's current base.
/// The base is plain-file data only when no verified checkpoint exists. For a file of a
/// read-and-write SharePoint or GitHub library, the held current bytes are first brought into the
/// room's history when they differ (see [`crate::sharepoint_live::align_base`]).
pub(crate) async fn live_base(
    State(state): State<AppState>,
    caller: RoomCaller,
    Path(id): Path<String>,
    query: Result<Query<LiveBaseQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let doc = DocId(parse_id(&id)?);
    caller.admits(doc)?;
    let db = state.db();
    db.doc_access(caller.user.id, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let query = query_of(query)?;
    if let Some(kind) = crate::ws::staged_kind(crate::source_write::saves_to(&state, doc).await?) {
        crate::sharepoint_live::align_base(&state, doc, kind).await?;
    }
    let at = Seq(query.at);
    let loaded = db
        .load_live(doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    if loaded.format.is_none()
        && loaded.open_session.is_none()
        && loaded.verified_checkpoint.is_none()
        && loaded.unverified_checkpoints.is_empty()
        && loaded.head == Seq(0)
    {
        return Ok(ApiError::NotFound.into_response());
    }
    if at != loaded.verified_through {
        return Ok(StatusCode::CONFLICT.into_response());
    }
    let mut headers = HeaderMap::new();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    match loaded.verified_checkpoint {
        Some(checkpoint) if !checkpoint.session_data.is_empty() => {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            // The checkpoint loads under the stamp of the entry at its position, as the editors
            // that applied that entry calculated under it; the page needs both headers.
            // The checkpoint keeps its own copy, so the 30-day sweep of the entry leaves the
            // headers in; only a checkpoint recorded without one leaves them out, and the page
            // then cannot load this base.
            let stamp = db
                .live_base_stamp(doc, at)
                .await
                .map_err(|e| ApiError::unavailable(&e))?
                .map(|(stamped, seed)| (stamped.unix_timestamp_nanos() / 1_000_000, seed));
            if let Some((at_ms, seed)) = stamp
                && let Ok(at_ms) = i64::try_from(at_ms)
            {
                headers.insert(
                    HeaderName::from_static(LIVE_AT_MS_HEADER),
                    HeaderValue::from(at_ms),
                );
                headers.insert(
                    HeaderName::from_static(LIVE_SEED_HEADER),
                    HeaderValue::from(seed),
                );
            }
            let mut response = Body::from(checkpoint.session_data).into_response();
            *response.headers_mut() = headers;
            Ok(response)
        }
        _ => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            *response.headers_mut() = headers;
            Ok(response)
        }
    }
}

/// `PUT /api/docs/{id}/live-media/{sha256}`: keeps a picture pasted while editing together, for
/// the document's other editors to fetch. The caller must be able to edit the document, which
/// must open in a live room: `409 source_read_only` in a connected library that takes no live
/// checkpoint, `409 not_live` for any other document with no live room. The body is the
/// picture, of a type in [`LIVE_PICTURE_TYPES`], or for a PdfCraft document also a stream's
/// data as [`LIVE_PDF_DATA_TYPE`] (`400` otherwise), at most 32 MiB (`413`), and its SHA-256
/// must be the one in the path, 64 lowercase hexadecimal digits (`400`). `204` once it is
/// kept, also when it was already; `507 quota_exceeded` when the document's media would pass
/// [`records::MAX_LIVE_MEDIA_BYTES`], or for a PDF [`LIVE_PDF_MEDIA_PER_BYTE`] times its
/// current file's size when that is more. No site quota is used.
pub(crate) async fn put_live_media(
    State(state): State<AppState>,
    caller: RoomCaller,
    Path((id, sha256)): Path<(String, String)>,
    headers: HeaderMap,
    request: Request,
) -> Result<StatusCode, ApiError> {
    let doc = DocId(parse_id(&id)?);
    caller.admits(doc)?;
    let access = state
        .db()
        .doc_access(caller.user.id, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    if !access.can_edit() {
        return Err(access.refusal().into());
    }
    super::nodes::require_live_allowed(state.db(), doc).await?;
    let editor = state
        .db()
        .document(doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?
        .editor;
    let saves = crate::source_write::saves_to(&state, doc).await?;
    if room_kind_of(&state, doc, editor, saves).await? != RoomKind::Live {
        return Err(ApiError::NotLive);
    }
    let sha256 = parse_sha256(&sha256).ok_or(ApiError::BadRequest)?;
    let pdf = editor == Editor::PdfCraft;
    let mime = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            LIVE_PICTURE_TYPES
                .into_iter()
                .find(|kind| *kind == value)
                .or_else(|| (pdf && value == LIVE_PDF_DATA_TYPE).then_some(LIVE_PDF_DATA_TYPE))
        })
        .ok_or(ApiError::BadRequest)?;
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok());
    if declared.is_some_and(|length| length > MAX_LIVE_PICTURE_BYTES) {
        return Err(ApiError::TooLarge);
    }
    let bytes = read_at_most(request.into_body(), MAX_LIVE_PICTURE_BYTES).await?;
    if <[u8; 32]>::from(Sha256::digest(&bytes)) != sha256 {
        return Err(ApiError::BadRequest);
    }
    let cap = if pdf {
        let size = state
            .db()
            .current_sizes(&[doc])
            .await
            .map_err(|e| ApiError::unavailable(&e))?
            .first()
            .map_or(0, |(_, size)| *size);
        records::MAX_LIVE_MEDIA_BYTES.max(size.saturating_mul(LIVE_PDF_MEDIA_PER_BYTE))
    } else {
        records::MAX_LIVE_MEDIA_BYTES
    };
    match state
        .db()
        .put_live_media(doc, sha256, mime, &bytes, cap)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
    {
        LiveMediaPut::Kept => Ok(StatusCode::NO_CONTENT),
        LiveMediaPut::Full => Err(ApiError::QuotaExceeded),
    }
}

/// `GET /api/docs/{id}/live-media/{sha256}`: a picture [`put_live_media`] kept for this
/// document, to anyone who may read it; `404` when there is none. It is handed out as an
/// attachment that a browser neither sniffs nor runs (an SVG may carry script), and cached
/// privately for a year, the address naming the bytes.
pub(crate) async fn live_media(
    State(state): State<AppState>,
    caller: RoomCaller,
    Path((id, sha256)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let doc = DocId(parse_id(&id)?);
    caller.admits(doc)?;
    let db = state.db();
    db.doc_access(caller.user.id, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let sha256 = parse_sha256(&sha256).ok_or(ApiError::NotFound)?;
    let (mime, bytes) = db
        .live_media(doc, sha256)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, header_value(&mime)?);
    headers.insert(CONTENT_DISPOSITION, HeaderValue::from_static("attachment"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    Ok((headers, bytes).into_response())
}

/// The whole of `body`, which may bring at most `limit` bytes: `413` past it, as soon as more
/// arrives, and `400` when it cannot be read.
async fn read_at_most(body: Body, limit: usize) -> Result<Vec<u8>, ApiError> {
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ApiError::BadRequest)?;
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(ApiError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Which bytes of a file a download sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Span {
    /// All of them.
    Whole,
    /// From `start` to `end`, both included.
    Part { start: u64, end: u64 },
    /// The range asked for starts beyond the end.
    Unsatisfiable,
}

/// The bytes of a file of `size` bytes that the `Range` header `range` asks for. One range of
/// bytes is served (`a-b`, `a-` or the suffix `-n`); anything else, several ranges included, is
/// ignored and the whole file is sent.
fn span_of(range: Option<&HeaderValue>, size: u64) -> Span {
    let number = |text: &str| -> Option<u64> {
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    };
    let Some(spec) = range
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().strip_prefix("bytes="))
    else {
        return Span::Whole;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return Span::Whole;
    };
    if spec.contains(',') {
        return Span::Whole;
    }
    let (first, last) = (first.trim(), last.trim());
    if first.is_empty() {
        let Some(suffix) = number(last) else {
            return Span::Whole;
        };
        if suffix == 0 || size == 0 {
            return Span::Unsatisfiable;
        }
        let suffix = suffix.min(size);
        return Span::Part {
            start: size - suffix,
            end: size - 1,
        };
    }
    let Some(start) = number(first) else {
        return Span::Whole;
    };
    let end = if last.is_empty() {
        None
    } else {
        match number(last) {
            Some(end) if end >= start => Some(end),
            _ => return Span::Whole,
        }
    };
    if start >= size {
        return Span::Unsatisfiable;
    }
    let last_byte = size - 1;
    Span::Part {
        start,
        end: end.map_or(last_byte, |end| end.min(last_byte)),
    }
}

/// How a file's bytes are handed out: as a download, as a preview a browser shows, or to the
/// page's editor.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Delivery {
    /// The `Content-Type`, fixed by the server, never read from the bytes.
    content_type: &'static str,
    /// `inline` (a preview) or `attachment` (a download); none for the editor's read.
    disposition: Option<&'static str>,
    /// Whether one byte range is served when asked for.
    ranges: bool,
}

/// Every download: an attachment of no particular type, in ranges when asked.
const DOWNLOAD: Delivery = Delivery {
    content_type: "application/octet-stream",
    disposition: Some("attachment"),
    ranges: true,
};

/// The editor's read: a download's answer without `Content-Disposition`. A download manager
/// watching the browser takes over answers that call themselves attachments, which leaves the
/// editor without the file; this one names no file, and a browser that opens its address still
/// neither sniffs nor renders it (`nosniff`, the sandbox policy, a type of no particular kind).
const EDITOR_READ: Delivery = Delivery {
    disposition: None,
    ..DOWNLOAD
};

impl Delivery {
    /// A preview of the type `preview`: shown in the page, in ranges for audio and video.
    fn preview(preview: PreviewType) -> Self {
        Self {
            content_type: preview.content_type,
            disposition: Some("inline"),
            ranges: preview.ranges(),
        }
    }
}

/// A file's bytes as every download answers them: an attachment named `name`, of type
/// `application/octet-stream`, that a browser neither sniffs nor renders (`nosniff`, a sandbox
/// policy), never cached, naming its revision, with `Accept-Ranges: bytes`. When `range` asks
/// for one byte range it is `206` with that range and its `Content-Range`, or `416` if it
/// starts beyond the end. The bytes stream from the content store (an old version's from Git);
/// a version whose content is missing from the store is logged and answers `503`. Content the
/// malware scanner holds (see [`records::ScanState`]) answers `423 held {scan}`, whichever
/// version it is.
pub(crate) async fn file_answer(
    state: &AppState,
    name: &str,
    current: Current,
    range: Option<&HeaderValue>,
) -> Result<Response, ApiError> {
    current_answer(state, name, current, range, DOWNLOAD).await
}

/// The headers every answer handing out a file's bytes carries: its type and disposition
/// from `delivery`, `nosniff`, the sandbox policy, `no-store`, and its revision.
fn byte_headers(
    name: &str,
    revision: &RevisionId,
    delivery: Delivery,
) -> Result<HeaderMap, ApiError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(delivery.content_type),
    );
    if let Some(kind) = delivery.disposition {
        headers.insert(CONTENT_DISPOSITION, header_value(&disposition(kind, name))?);
    }
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static(REVISION_HEADER),
        header_value(&revision.to_string())?,
    );
    Ok(headers)
}

/// A file's bytes as `delivery` hands them out, with the headers of [`file_answer`]; a range is
/// served only when `delivery` allows ranges (the whole file otherwise, without
/// `Accept-Ranges`).
async fn current_answer(
    state: &AppState,
    name: &str,
    current: Current,
    range: Option<&HeaderValue>,
    delivery: Delivery,
) -> Result<Response, ApiError> {
    let Some(parts) = current.into_parts()? else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    require_available(state, &parts.content).await?;
    let mut headers = byte_headers(name, &parts.revision, delivery)?;
    let range = if delivery.ranges {
        headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        range
    } else {
        None
    };
    let size = parts.content.size();
    let file = match &parts.content {
        Content::Blob(blob) => Some(open_content(state, &parts.revision, *blob).await?),
        Content::Inline(_) => None,
    };
    let (status, start, length) = match span_of(range, size) {
        Span::Whole => (StatusCode::OK, 0, size),
        Span::Part { start, end } => {
            headers.insert(
                CONTENT_RANGE,
                header_value(&format!("bytes {start}-{end}/{size}"))?,
            );
            (StatusCode::PARTIAL_CONTENT, start, end - start + 1)
        }
        Span::Unsatisfiable => {
            headers.insert(CONTENT_RANGE, header_value(&format!("bytes */{size}"))?);
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response());
        }
    };
    headers.insert(CONTENT_LENGTH, header_value(&length.to_string())?);
    let body = match (parts.content, file) {
        (_, Some(file)) => Body::from_stream(file_stream(file, start, length, parts.held)?),
        (Content::Inline(bytes), None) => {
            let from = usize::try_from(start).map_err(|e| ApiError::unavailable(&e))?;
            let to = usize::try_from(start + length).map_err(|e| ApiError::unavailable(&e))?;
            Body::from(bytes.get(from..to).unwrap_or_default().to_vec())
        }
        (Content::Blob(_), None) => return Err(ApiError::Unavailable),
    };
    Ok((status, headers, body).into_response())
}

/// `GET /api/docs/{id}/preview`: the document's current version for a browser to show (see
/// [`preview_answer`]). `404` if the caller has no role on it.
pub(crate) async fn preview(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let doc = DocId(parse_id(&id)?);
    let document = viewed_document(&state, &signed, doc).await?;
    preview_answer(&state, &document, headers.get(RANGE)).await
}

/// The document `doc`, if the signed-in caller has a role on it; `404` otherwise.
async fn viewed_document(
    state: &AppState,
    signed: &Signed,
    doc: DocId,
) -> Result<records::Document, ApiError> {
    let db = state.db();
    db.doc_access(signed.session.user.id, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    db.document(doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)
}

/// The preview of `document`'s current version: only for the types of
/// [`previews::preview_type`], served as the type its extension fixes, with the headers of a
/// download but `Content-Disposition: inline`. Audio and video are served in one byte range
/// when asked (`206`, `416`); text is the first MiB, only if it is UTF-8 (a character the cut
/// splits is left out). `415 no_preview` for any other type and for text that is not UTF-8;
/// `423 held {scan}` while the malware scanner holds the content; `204` if the document has
/// no version yet.
pub(crate) async fn preview_answer(
    state: &AppState,
    document: &records::Document,
    range: Option<&HeaderValue>,
) -> Result<Response, ApiError> {
    let kind = previews::preview_type(&document.name).ok_or(ApiError::NoPreview)?;
    let doc = document.id;
    let current = current_content(state, doc).await?;
    if matches!(current, Current::None) {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if kind.kind != PreviewKind::Text {
        return current_answer(
            state,
            &document.name,
            current,
            range,
            Delivery::preview(kind),
        )
        .await;
    }
    let parts = current.into_parts()?.ok_or(ApiError::NoPreview)?;
    require_available(state, &parts.content).await?;
    let cut = parts.content.size() > previews::TEXT_PREVIEW_BYTES;
    let start = read_start(
        state,
        &parts.revision,
        &parts.content,
        previews::TEXT_PREVIEW_BYTES,
    )
    .await?;
    let text = previews::text_preview(start, cut).ok_or(ApiError::NoPreview)?;
    let mut headers = byte_headers(&document.name, &parts.revision, Delivery::preview(kind))?;
    headers.insert(CONTENT_LENGTH, header_value(&text.len().to_string())?);
    Ok((StatusCode::OK, headers, text).into_response())
}

/// At most the first `limit` bytes of `stored`'s content.
pub(crate) async fn read_start(
    state: &AppState,
    revision: &RevisionId,
    content: &Content,
    limit: u64,
) -> Result<Vec<u8>, ApiError> {
    let blob = match content {
        Content::Inline(bytes) => {
            let end = usize::try_from(limit).map_or(bytes.len(), |limit| limit.min(bytes.len()));
            return Ok(bytes.get(..end).unwrap_or_default().to_vec());
        }
        Content::Blob(blob) => *blob,
    };
    let file = open_content(state, revision, blob).await?;
    tokio::task::spawn_blocking(move || {
        let mut start = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(file, limit), &mut start)?;
        Ok::<_, std::io::Error>(start)
    })
    .await
    .map_err(|e| ApiError::unavailable(&e))?
    .map_err(|e| ApiError::unavailable(&e))
}

/// Query of `GET /api/docs/{id}/thumbnail`.
#[derive(Deserialize)]
pub(crate) struct ThumbnailQuery {
    /// `large` for the Album view's thumbnail; the small one when absent.
    size: Option<String>,
}

/// `GET /api/docs/{id}/thumbnail?size=`: a PNG of the document's current version at most 256
/// pixels on its longer side, or with `size=large` a JPEG (a PNG for a picture with
/// transparency) at most 720, turned upright as its EXIF orientation says, made on the server
/// the first time it is asked for and kept beside the content store (see
/// [`previews::thumbnail`]). `422` for any other size. For PNG, JPEG, GIF (its first frame) and WebP
/// files; `415 no_thumbnail` for any other type, for a document with no version, and for an
/// image that cannot be decoded within the limits. `423 held {scan}` while the malware scanner
/// holds the content; `404` if the caller has no role on the document; `503 busy` when no turn
/// to make it came free in time (nothing is remembered: asking again later may work). It may be cached
/// privately for five minutes: it shows no more than the listing does.
pub(crate) async fn thumbnail(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    query: Result<Query<ThumbnailQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let doc = DocId(parse_id(&id)?);
    let size = match query_of(query)?.size.as_deref() {
        None => previews::ThumbSize::Small,
        Some("large") => previews::ThumbSize::Large,
        Some(_) => return Err(ApiError::InvalidRequest),
    };
    let document = viewed_document(&state, &signed, doc).await?;
    if !previews::has_thumbnail(&document.name) {
        return Err(ApiError::NoThumbnail);
    }
    let parts = current_content(&state, doc)
        .await?
        .into_parts()?
        .ok_or(ApiError::NoThumbnail)?;
    require_available(&state, &parts.content).await?;
    // Content kept inline in Git predates the content store and is never an image.
    let Content::Blob(blob) = parts.content else {
        return Err(ApiError::NoThumbnail);
    };
    let made = state
        .thumbnailer()
        .make(Arc::clone(state.blobs()), blob.sha256, size)
        .await;
    let path = match made {
        Ok(path) => path,
        // No turn came free: nothing is remembered, and the page may ask again.
        Err(ThumbError::Busy) => return Err(ApiError::Busy),
        Err(e) => {
            if matches!(
                e,
                ThumbError::Io(_)
                    | ThumbError::Store(_)
                    | ThumbError::Task(_)
                    | ThumbError::Missing
            ) {
                eprintln!(
                    "sharecraft-server: cannot make the thumbnail of content {}: {e}",
                    blob.hex()
                );
            }
            return Err(ApiError::NoThumbnail);
        }
    };
    let png = match tokio::fs::read(&path).await {
        Ok(png) => png,
        // Erased meanwhile with its content.
        Err(_) => return Err(ApiError::NoThumbnail),
    };
    let kind = if path.extension().is_some_and(|e| e == "jpg") {
        "image/jpeg"
    } else {
        "image/png"
    };
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    headers.insert(CONTENT_LENGTH, header_value(&png.len().to_string())?);
    Ok((StatusCode::OK, headers, png).into_response())
}

fn header_value(text: &str) -> Result<HeaderValue, ApiError> {
    HeaderValue::from_str(text).map_err(|e| ApiError::unavailable(&e))
}

/// The stored content `blob` of `revision`, opened for reading. Content missing from the store,
/// or not of its recorded size, is logged and answers `503`.
async fn open_content(
    state: &AppState,
    revision: &RevisionId,
    blob: BlobRef,
) -> Result<std::fs::File, ApiError> {
    let blobs = Arc::clone(state.blobs());
    let opened = tokio::task::spawn_blocking(move || {
        let file = blobs.store().open_blob(&blob.sha256)?;
        match file {
            Some(file) if file.metadata()?.len() == blob.size => Ok(Some(file)),
            Some(_) | None => Ok::<_, revisions::BlobError>(None),
        }
    })
    .await
    .map_err(|e| ApiError::unavailable(&e))?
    .map_err(|e| ApiError::unavailable(&e))?;
    opened.ok_or_else(|| {
        eprintln!(
            "sharecraft-server: content {} of revision {revision} is missing from the content \
             store",
            blob.hex()
        );
        ApiError::Unavailable
    })
}

/// `length` bytes of `file` from `start`, read a chunk at a time as the client takes them.
fn file_stream(
    mut file: std::fs::File,
    start: u64,
    length: u64,
    held: Option<Held>,
) -> Result<impl Stream<Item = std::io::Result<Bytes>>, ApiError> {
    file.seek(SeekFrom::Start(start))
        .map_err(|e| ApiError::unavailable(&e))?;
    let reader = tokio::fs::File::from_std(file).take(length);
    Ok(futures_util::stream::unfold(
        (Some(reader), held),
        |(reader, held)| async move {
            let mut reader = reader?;
            let mut buf = vec![0u8; DOWNLOAD_CHUNK];
            match reader.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some((Ok(Bytes::from(buf)), (Some(reader), held)))
                }
                // The response ends after the error.
                Err(e) => Some((Err(e), (None, held))),
            }
        },
    ))
}

/// `PUT /api/docs/{id}/content?base=<id>`: the seat holder saves the file as the document's
/// next revision, made from revision `base` (none if the document has none yet). The request
/// carries the seat token in `X-ShareCraft-Seat`.
///
/// The role, and with the file session the seat, the token and the base revision, are checked
/// before the body is read, so a save that would be refused stores nothing. The body streams
/// into the content store, and a reference to it is handed to the document's file session and
/// nothing else, which checks the save again; the save finishes even if the caller goes away.
/// Its bytes are reserved against the site's quota before they are handed on (`507
/// quota_exceeded` when the site has no room); the reservation is given back once the session
/// answers, the version written having been counted with its commit. A save refused after its
/// body was stored has that content erased, unless something else names it. A file of a
/// read-and-write S3 library reserves nothing: its session stages the save for the bucket.
pub(crate) async fn save(
    State(state): State<AppState>,
    signed: Signed,
    Path(id): Path<String>,
    query: Result<Query<SaveQuery>, QueryRejection>,
    headers: HeaderMap,
    request: Request,
) -> Result<Response, ApiError> {
    let doc = DocId(parse_id(&id)?);
    let user = signed.session.user.id;
    let db = state.db();
    let access = db
        .doc_access(user, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    if !access.can_edit() {
        return Err(access.refusal().into());
    }
    // A file of a connected library opens with a read-only seat, so nobody holds a token for
    // it; refused in words all the same, before the body is read. A read-and-write library's
    // file is saved through its session, which stages it for the store: its bytes live there,
    // so no site quota is reserved or used.
    let external = match writable_place(db, user, doc.into()).await? {
        Place::Ordinary => false,
        Place::External(_) => true,
    };
    let document = db
        .document(doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    // A text document is edited in its room, never as a file; a file no editor opens takes
    // new versions only by upload.
    if !document.editor.opens_in_editor() {
        return Err(ApiError::BadRequest);
    }
    let base = match query_of(query)?.base {
        Some(text) => Some(RevisionId::from_str(&text).map_err(|_| ApiError::BadRequest)?),
        None => None,
    };
    let token = headers
        .get(SEAT_HEADER)
        .and_then(|value| value.to_str().ok())
        .ok_or(ApiError::Forbidden)?
        .to_owned();
    if let Some(refused) = state
        .rooms()
        .check_save(doc, user, &token, base.clone())
        .await
    {
        return Ok(save_answer(refused));
    }
    let (held, reservation) = if external {
        (body_blob(&state, request).await?, None)
    } else {
        let site = site_of(&state, doc.into()).await?;
        room_for_body(&state, site, &headers).await?;
        let held = body_blob(&state, request).await?;
        let (held, reservation) = reserve_held(&state, site, held).await?;
        (held, Some(reservation))
    };

    let reply = {
        let state = state.clone();
        to_completion(async move {
            // Moved to another site while the body arrived: judged there.
            let reservation = match reservation {
                Some(reservation) => match follow_node(&state, reservation, doc.into()).await {
                    Ok(reservation) => Some(reservation),
                    Err(e) => {
                        discard(&state, held).await;
                        return Err(e);
                    }
                },
                None => None,
            };
            let blob = held.blob();
            let reply = state.rooms().save_file(doc, user, &token, base, blob).await;
            // Saved or unchanged, a version (or, for a bucket file, its pending write and the
            // cache pin) names the content.
            if !matches!(reply, SaveReply::Saved(_) | SaveReply::Unchanged(_)) {
                discard(&state, held).await;
            }
            if let Some(reservation) = reservation {
                release(state.db(), reservation).await;
            }
            Ok(reply)
        })
        .await?
    };
    Ok(save_answer(reply))
}

/// `PUT /api/docs/{id}/live-checkpoint?ticket=&at=[&base=]`: a live participant's checkpoint
/// for the write ticket the live room gave it. The caller must be able to edit the document,
/// and the ticket must be theirs, unused and unexpired, for exactly this position and base;
/// otherwise `403` (`404` without access) before any of the body is read. The body is the
/// editor's opaque session data (`x-sharecraft-session-data-length` bytes, at most 8 MiB,
/// none without the header) followed by the file bytes, which stream into the content store
/// as a save's do, reserved against the site's quota. Answers `{revision}` once Git and the
/// database hold the checkpoint (current, not yet verified); `409 {current}` when the
/// document has a revision it was not based on; `503` when it could not be stored.
pub(crate) async fn live_checkpoint(
    State(state): State<AppState>,
    caller: RoomCaller,
    Path(id): Path<String>,
    query: Result<Query<LiveCheckpointQuery>, QueryRejection>,
    headers: HeaderMap,
    request: Request,
) -> Result<Response, ApiError> {
    let doc = DocId(parse_id(&id)?);
    caller.admits(doc)?;
    let user = caller.user.id;
    let access = state
        .db()
        .doc_access(user, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    if !access.can_edit() {
        return Err(access.refusal().into());
    }
    // Only an ordinary or a read-and-write SharePoint library takes a checkpoint.
    super::nodes::require_live_allowed(state.db(), doc).await?;
    let query = query_of(query)?;
    let base = match query.base {
        Some(text) => Some(RevisionId::from_str(&text).map_err(|_| ApiError::BadRequest)?),
        None => None,
    };
    let at = Seq(query.at);
    // The lengths are read before the ticket is claimed, so a request refused for them does not
    // use the ticket up.
    let session_length = match headers.get(SESSION_DATA_HEADER) {
        None => 0,
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|text| text.trim().parse::<usize>().ok())
            .ok_or(ApiError::BadRequest)?,
    };
    if session_length > MAX_SESSION_DATA_BYTES {
        return Err(ApiError::TooLarge);
    }
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let session_bytes = u64::try_from(session_length).map_err(|_| ApiError::TooLarge)?;
    if declared.is_some_and(|length| {
        length < session_bytes
            || length.saturating_sub(session_bytes) > state.config().max_file_bytes
    }) {
        return Err(ApiError::TooLarge);
    }
    // The most bytes this upload can bring, which sets the claimed ticket's deadline.
    let length =
        declared.unwrap_or_else(|| state.config().max_file_bytes.saturating_add(session_bytes));
    let link = state.rooms().live_link(doc).ok_or(ApiError::Forbidden)?;
    let (reply, answer) = oneshot::channel();
    let claim = LiveCommand::CheckpointClaim {
        user,
        ticket: query.ticket,
        at,
        base: base.clone(),
        length,
        reply,
    };
    if link.commands.send(claim).await.is_err() || !answer.await.unwrap_or(false) {
        return Err(ApiError::Forbidden);
    }
    let site = site_of(&state, doc.into()).await?;
    room_for_body(&state, site, &headers).await?;
    let (session_data, rest) = read_prefix(request.into_body(), session_length).await?;
    let held = body_blob(&state, Request::new(rest)).await?;
    // The identity data is stored with the checkpoint and counts against the quota as well.
    let (held, reservation) = reserve_held_with(&state, site, held, session_bytes).await?;

    let reply = {
        let state = state.clone();
        to_completion(async move {
            let reservation = match follow_node(&state, reservation, doc.into()).await {
                Ok(reservation) => reservation,
                Err(e) => {
                    discard(&state, held).await;
                    return Err(e);
                }
            };
            let (reply, answer) = oneshot::channel();
            let upload = LiveCommand::CheckpointUpload {
                user,
                ticket: query.ticket,
                at,
                base,
                blob: held.blob(),
                session_data,
                reply,
            };
            let reply = if link.commands.send(upload).await.is_ok() {
                answer.await.unwrap_or(LiveCheckpointReply::Failed)
            } else {
                LiveCheckpointReply::Failed
            };
            if !matches!(reply, LiveCheckpointReply::Saved { .. }) {
                discard(&state, held).await;
            }
            release(state.db(), reservation).await;
            Ok(reply)
        })
        .await?
    };
    Ok(live_answer(reply))
}

/// `POST /api/docs/{id}/live-checkpoint/hash` with `{ticket, at, sha256, session_sha256}`: the
/// SHA-256 of the bytes a verifying participant wrote independently for its verify ticket, and
/// of the session data it would upload with them; both must match. Refused like an
/// upload (`403`, `404`) unless the ticket is the caller's, unused and unexpired for exactly
/// this position; `202` once the room has compared it with the stored checkpoint (a match
/// verifies it, a mismatch keeps it unverified and asks the caller for its own bytes); `503`
/// when the verification could not be stored.
pub(crate) async fn live_checkpoint_hash(
    State(state): State<AppState>,
    caller: RoomCaller,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<LiveHashBody>,
) -> Result<Response, ApiError> {
    let doc = DocId(parse_id(&id)?);
    caller.admits(doc)?;
    let user = caller.user.id;
    let access = state
        .db()
        .doc_access(user, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    if !access.can_edit() {
        return Err(access.refusal().into());
    }
    // A hash can lead to major versions being stored: refused where a checkpoint is.
    super::nodes::require_live_allowed(state.db(), doc).await?;
    let sha256 = parse_sha256(&body.sha256).ok_or(ApiError::BadRequest)?;
    let session_sha256 = parse_sha256(&body.session_sha256).ok_or(ApiError::BadRequest)?;
    let link = state.rooms().live_link(doc).ok_or(ApiError::Forbidden)?;
    let (reply, answer) = oneshot::channel();
    let hash = LiveCommand::CheckpointHash {
        user,
        ticket: body.ticket,
        at: Seq(body.at),
        sha256,
        session_sha256,
        reply,
    };
    if link.commands.send(hash).await.is_err() {
        return Err(ApiError::Forbidden);
    }
    Ok(live_answer(
        answer.await.unwrap_or(LiveCheckpointReply::Refused),
    ))
}

/// 64 lowercase hexadecimal digits as 32 bytes.
fn parse_sha256(text: &str) -> Option<[u8; 32]> {
    let digits = text.as_bytes();
    if digits.len() != 64 {
        return None;
    }
    let value = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0; 32];
    for (byte, [high, low]) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = (value(*high)? << 4) | value(*low)?;
    }
    Some(bytes)
}

/// Splits the first `length` bytes off `body`, reading no further; `400` when it ends first.
async fn read_prefix(body: Body, length: usize) -> Result<(Vec<u8>, Body), ApiError> {
    let mut stream = body.into_data_stream();
    let mut prefix = Vec::with_capacity(length.min(DOWNLOAD_CHUNK));
    let mut rest = None;
    while prefix.len() < length {
        let mut chunk = match stream.next().await {
            Some(Ok(chunk)) => chunk,
            Some(Err(_)) | None => return Err(ApiError::BadRequest),
        };
        let wanted = length.saturating_sub(prefix.len());
        if chunk.len() > wanted {
            let head = chunk.split_to(wanted);
            prefix.extend_from_slice(&head);
            rest = Some(chunk);
        } else {
            prefix.extend_from_slice(&chunk);
        }
    }
    let first = futures_util::stream::iter(rest.map(Ok::<Bytes, axum::Error>));
    Ok((prefix, Body::from_stream(first.chain(stream))))
}

/// The HTTP answer to the live room's checkpoint reply.
fn live_answer(reply: LiveCheckpointReply) -> Response {
    match reply {
        LiveCheckpointReply::Saved { revision } => {
            Json(json!({ "revision": revision })).into_response()
        }
        LiveCheckpointReply::Accepted => StatusCode::ACCEPTED.into_response(),
        LiveCheckpointReply::Refused => ApiError::Forbidden.into_response(),
        LiveCheckpointReply::Stale { current } => {
            (StatusCode::CONFLICT, Json(json!({ "current": current }))).into_response()
        }
        LiveCheckpointReply::Failed => ApiError::Unavailable.into_response(),
    }
}

/// The answer to a save (or an uploaded new version) the file session answered with `reply`.
pub(super) fn save_answer(reply: SaveReply) -> Response {
    match reply {
        SaveReply::Saved(revision) => saved(&revision, true),
        SaveReply::Unchanged(revision) => saved(&revision, false),
        SaveReply::NotHolder => ApiError::Forbidden.into_response(),
        SaveReply::Conflict { current } => (
            StatusCode::CONFLICT,
            Json(json!({ "current": current.map(|r| r.to_string()) })),
        )
            .into_response(),
        SaveReply::Failed => ApiError::Unavailable.into_response(),
        // Distinct from a failed write: nothing was tried, and trying again later may work.
        SaveReply::Busy => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "busy" })),
        )
            .into_response(),
        SaveReply::BeingEdited => ApiError::BeingEdited.into_response(),
    }
}

/// The answer to a save that stored (or found equal) `revision`.
fn saved(revision: &RevisionId, changed: bool) -> Response {
    Json(json!({ "revision": revision.to_string(), "changed": changed })).into_response()
}

/// `POST /api/docs/upload?parent=<id>&name=<file name>[&on_conflict=<choice>]`: creates a
/// document from the bytes sent in the library or folder `parent` (of which the caller must be
/// an editor), with them as its first revision. The document inherits its access from there.
/// The editor is the one whose extension ends the name (`other` when none does). The name and
/// the size are checked against the file policies of the library it goes into
/// (`422 blocked_file_type {extension}`, `413 file_too_large {limit}`). The name is trimmed and its refused
/// characters become `_` (the answer then says so: `renamed {from, to}`). The caller's right to
/// add there and the name are checked before the body is read (and again when the document is
/// made): a name taken there is `409 name_taken {suggested}` unless `on_conflict` chooses
/// `replace` (a new version of the file there, saved through its file session, answered as a
/// save; `409 being_edited` while someone holds its seat), `keep_both` (the suggested name) or
/// `skip` (`200 {skipped: true}`, the body unread). The bytes then stream into the content
/// store and are reserved against the site's quota (`507 quota_exceeded` when it has no room),
/// and are claimed for the revision before it is committed. Content stored for an upload that
/// is then refused, or fails, is erased unless something else names it. If they cannot be
/// stored after the document was made, the document stays, empty, and the answer is `503`
/// naming it. `409 source_read_only` in a library connected to a source, before the body is
/// read, except a read-and-write S3 library, where the file is staged for its bucket (see
/// [`upload_external`]).
pub(crate) async fn upload(
    State(state): State<AppState>,
    signed: Signed,
    query: Result<Query<UploadQuery>, QueryRejection>,
    request: Request,
) -> Result<Response, ApiError> {
    let query = query_of(query)?;
    let parent = NodeId(parse_id(&query.parent.ok_or(ApiError::BadRequest)?)?);
    let asked = query.name.ok_or(ApiError::BadRequest)?;
    let choice = conflict_choice(query.on_conflict.as_deref())?;
    let (name, editor, cleaned_from) = clean_upload_name(&asked)?;
    let user = signed.session.user;
    // A replace is a new version of a file in `parent`, so the one check covers both. Into a
    // read-and-write library the file goes to its store.
    if let Place::External(store) = writable_place(state.db(), user.id, parent).await? {
        return upload_external(
            state,
            user,
            (parent, store),
            (name, editor, cleaned_from),
            choice,
            request,
        )
        .await;
    }
    let declared = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let named = settle_name(&state, &user, parent, &name, editor, choice, declared).await?;
    if let Some(answer) = named.answer() {
        return Ok(answer);
    }
    let site = site_of(&state, parent).await?;
    room_for_body(&state, site, request.headers()).await?;
    let held = body_blob(&state, request).await?;
    if held.blob().size == 0 {
        discard(&state, held).await;
        return Err(ApiError::BadRequest);
    }
    let (held, reservation) = reserve_held(&state, site, held).await?;
    let keep_both = choice == Some(NameConflict::KeepBoth);

    to_completion(async move {
        // Moved to another site while the body arrived: judged there.
        let place = match &named {
            Named::Replace { doc, .. } => (*doc).into(),
            _ => parent,
        };
        let reservation = match follow_node(&state, reservation, place).await {
            Ok(reservation) => reservation,
            Err(e) => {
                discard(&state, held).await;
                return Err(e);
            }
        };
        let answer = match named {
            Named::New {
                name: final_name,
                editor,
                renamed,
            } => {
                let created =
                    create_uploaded(&state, &user, parent, &final_name, editor, held, keep_both)
                        .await;
                match created {
                    Ok(Created::Done { mut body, .. }) => {
                        let from = cleaned_from.as_deref().or(renamed.as_deref());
                        add_renamed(&mut body, from, &final_name);
                        Ok((StatusCode::CREATED, Json(body)).into_response())
                    }
                    Ok(Created::Failed(response)) => Ok(response),
                    Err(e) => Err(e),
                }
            }
            Named::Replace { doc, name, base } => {
                // The body may not have declared its length.
                match tree::check_policies(state.db(), doc.into(), &name, Some(held.blob().size))
                    .await
                {
                    Ok(()) => Ok(save_answer(
                        store_version(&state, &user, doc, &name, base, held).await,
                    )),
                    Err(e) => {
                        discard(&state, held).await;
                        Err(e.into())
                    }
                }
            }
            Named::Taken { .. } | Named::Skip | Named::Refused(_) => {
                discard(&state, held).await;
                Err(ApiError::Unavailable)
            }
        };
        // A version written was counted with its commit.
        release(state.db(), reservation).await;
        answer
    })
    .await
}

/// [`upload`] into a read-and-write library of an outside store: the content is staged and the
/// write worker writes it there. The name must make a key the store takes (`422 invalid_name`),
/// and the file must fit one write (`413`, before the body is read when it declares its
/// length). No site quota is used: the bytes live in the store. A new file answers as an
/// upload does with `"saving": true`; a replacement goes through the file's session, which
/// stages it, and is written at once.
async fn upload_external(
    state: AppState,
    user: User,
    (parent, store): (NodeId, Store),
    (name, editor, cleaned_from): (String, Editor, Option<String>),
    choice: Option<NameConflict>,
    request: Request,
) -> Result<Response, ApiError> {
    external_name_allowed(&state, parent, &store, &name).await?;
    let limit = write_limit(&state, &store)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let declared = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(ApiError::TooLarge);
    }
    let named = settle_name(&state, &user, parent, &name, editor, choice, declared).await?;
    if let Some(answer) = named.answer() {
        return Ok(answer);
    }
    let held = body_blob(&state, request).await?;
    if held.blob().size == 0 {
        discard(&state, held).await;
        return Err(ApiError::BadRequest);
    }
    if held.blob().size > limit {
        discard(&state, held).await;
        return Err(ApiError::TooLarge);
    }
    let keep_both = choice == Some(NameConflict::KeepBoth);
    to_completion(async move {
        match named {
            Named::New {
                name: final_name,
                editor,
                renamed,
            } => {
                let created =
                    create_staged(&state, &user, parent, &final_name, editor, held, keep_both)
                        .await?;
                match created {
                    Created::Done { mut body, .. } => {
                        let from = cleaned_from.as_deref().or(renamed.as_deref());
                        add_renamed(&mut body, from, &final_name);
                        Ok((StatusCode::CREATED, Json(body)).into_response())
                    }
                    Created::Failed(response) => Ok(response),
                }
            }
            Named::Replace { doc, name, base } => {
                match tree::check_policies(state.db(), doc.into(), &name, Some(held.blob().size))
                    .await
                {
                    Ok(()) => {
                        let reply = store_version(&state, &user, doc, &name, base, held).await;
                        if matches!(reply, SaveReply::Saved(_)) {
                            // A replacement is written at once, not after the coalescing wait.
                            if let Err(e) = state
                                .db()
                                .flush_write(doc.into(), time::OffsetDateTime::now_utc())
                                .await
                            {
                                eprintln!("sharecraft-server: database failure: {e}");
                            }
                            state.writes().wake();
                        }
                        Ok(save_answer(reply))
                    }
                    Err(e) => {
                        discard(&state, held).await;
                        Err(e.into())
                    }
                }
            }
            Named::Taken { .. } | Named::Skip | Named::Refused(_) => {
                discard(&state, held).await;
                Err(ApiError::Unavailable)
            }
        }
    })
    .await
}

/// Whether the new file `name` may go into `parent` of a read-and-write library of `store`: a
/// valid name (`422`), a folder the store knows (`409 source_action_unavailable`), and a name
/// the listing shows and, in a bucket, a key the bucket takes (`422 invalid_name`).
async fn external_name_allowed(
    state: &AppState,
    parent: NodeId,
    store: &Store,
    name: &str,
) -> Result<(), ApiError> {
    records::validate_node_name(name)?;
    let Some((library, path)) = staged_path(state.db(), parent, name).await? else {
        return Err(ApiError::SourceActionUnavailable);
    };
    let nameable = path
        .rsplit('/')
        .next()
        .is_some_and(|last| nameable_segment(last) && !records::reserved_name(last));
    // Only a bucket has keys; SharePoint judges its own names when the change is sent.
    let keyed = match store {
        Store::S3(_) => match state.s3().target(state, library).await {
            Ok(target) => object_key(&target, &path).is_some(),
            // Not approved, or unreadable: the worker reports it; the name is judged on its own.
            Err(_) => true,
        },
        Store::Queued(_) => true,
    };
    if !nameable || !keyed {
        return Err(ApiError::InvalidName);
    }
    // A file share and GitHub judge the path a new file will have (see
    // `write_queue::check_change`); SharePoint judges its names when the change is sent.
    if let Store::Queued(target) = store {
        crate::write_queue::check_change(state, target.kind, library, &path, name, false).await?;
    }
    Ok(())
}

/// A new blank document named `name` (already checked to end with `editor`'s extension), opened
/// in `editor`, in `parent` of a read-and-write library of `store`, for `user`: an empty file,
/// which its editor opens as its empty document (a PDF is a blank page instead, as an empty file
/// is not a PDF), sent through the path an upload into that
/// library takes ([`upload_external`]): the same name checks, the same `409 name_taken
/// {suggested}` for a taken name (nothing is chosen for a blank file), and the same staging, so
/// it is scanned and written to the bucket, or queued for SharePoint, as an upload is, with the
/// upload's `document.created` event. Answers `201` as an upload into the library does, with
/// `"saving": true`.
pub(crate) async fn create_blank_external(
    state: AppState,
    user: User,
    parent: NodeId,
    store: Store,
    name: String,
    editor: Editor,
) -> Result<Response, ApiError> {
    let content = if editor == Editor::PdfCraft {
        crate::blank_pdf::blank_pdf()
    } else {
        Vec::new()
    };
    let size = content.len() as u64;
    external_name_allowed(&state, parent, &store, &name).await?;
    let named = settle_name(&state, &user, parent, &name, editor, None, Some(size)).await?;
    if let Some(answer) = named.answer() {
        return Ok(answer);
    }
    let Named::New {
        name: final_name,
        editor,
        ..
    } = named
    else {
        return Err(ApiError::Unavailable);
    };
    let held = state
        .blobs()
        .write_bytes(content)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    to_completion(async move {
        match create_staged(&state, &user, parent, &final_name, editor, held, false).await? {
            Created::Done { body, .. } => Ok((StatusCode::CREATED, Json(body)).into_response()),
            Created::Failed(response) => Ok(response),
        }
    })
    .await
}

/// What [`create_uploaded`] made.
pub(crate) enum Created {
    /// The document `doc`, with its first revision `revision` (none for a file staged for a
    /// source, which has no revision of its own, and for a folder); `body` describes it.
    Done {
        doc: DocId,
        revision: Option<RevisionId>,
        body: Value,
    },
    /// The document was made but its content could not be stored: the answer to give.
    Failed(Response),
}

/// Creates a document named `name`, opened in `editor`, in `parent` for `user`, with the
/// content `held` (already in the content store) as its first revision: the tree record and
/// document row, then the revision, claimed before it is committed. Content of a document that
/// is refused or fails is erased unless something else names it. If it cannot be stored after
/// the document was made, the document stays, empty, and the answer is `503` naming it. With
/// `keep_both`, a name taken meanwhile is chosen again (the first free `name (2)`, `name (3)`
/// …) rather than refused, so the upload is not lost.
pub(crate) async fn create_uploaded(
    state: &AppState,
    user: &User,
    parent: NodeId,
    name: &str,
    editor: Editor,
    held: Held,
    keep_both: bool,
) -> Result<Created, ApiError> {
    let blob = held.blob();
    let id = DocId(Uuid::new_v4());
    let mut name = name.to_owned();
    let mut created =
        tree::create_document(state, user, parent, id, &name, editor, Some(blob.size)).await;
    for _ in 0..NAME_ATTEMPTS {
        if !(keep_both && matches!(created, Err(AccessError::NameTaken))) {
            break;
        }
        name = match tree::suggest_name(state.db(), parent, &name, editor).await {
            Ok(name) => name,
            Err(e) => {
                discard(state, held).await;
                return Err(ApiError::unavailable(&e));
            }
        };
        created =
            tree::create_document(state, user, parent, id, &name, editor, Some(blob.size)).await;
    }
    let document = match created {
        Ok(document) => document,
        Err(e) => {
            discard(state, held).await;
            return Err(match e {
                // The name is only an extension.
                AccessError::WrongExtension => ApiError::BadRequest,
                e => e.into(),
            });
        }
    };
    let access = match state.db().doc_access(user.id, id).await {
        Ok(access) => access,
        Err(e) => {
            discard(state, held).await;
            return Err(ApiError::unavailable(&e));
        }
    };
    let author = Author {
        id: user.id.0.to_string(),
        name: credited_name(&user.name),
    };
    let file_name = document.name.clone();
    let written = write_claimed(
        state.blobs(),
        Some(state.db()),
        Arc::clone(state.checkpointer()),
        id,
        blob,
        Origin::Upload,
        move |store| {
            store.write(&Checkpoint {
                doc: id,
                file_name: &file_name,
                blob,
                base: None,
                authors: std::slice::from_ref(&author),
                fields: &Map::new(),
            })
        },
    )
    .await;
    let revision = match written {
        Ok(Outcome::Written(revision) | Outcome::Unchanged(revision)) => revision,
        Err(e) => {
            eprintln!(
                "sharecraft-server: upload of document {} failed: {e:?}",
                id.0
            );
            discard(state, held).await;
            // The document stays, empty.
            let body = Json(json!({ "error": "unavailable", "document": id.0.to_string() }));
            return Ok(Created::Failed(
                (StatusCode::SERVICE_UNAVAILABLE, body).into_response(),
            ));
        }
    };
    // The claim is settled: the version names the content now.
    drop(held);
    record_first(
        state.checkpointer(),
        state.db(),
        state.events(),
        id,
        &revision,
    )
    .await;
    let body = json!({
        "id": document.id.0.to_string(),
        "name": document.name,
        "editor": document.editor,
        "access": access,
    });
    Ok(Created::Done {
        doc: id,
        revision: Some(revision),
        body,
    })
}

/// The `Content-Disposition` of a download of the file `name`: an attachment, with an ASCII
/// fallback name for old clients and the real name in `filename*` (RFC 6266, RFC 8187).
pub(crate) fn content_disposition(name: &str) -> String {
    disposition("attachment", name)
}

/// The `Content-Disposition` `kind` (`attachment` or `inline`) of the file `name`, with an ASCII
/// fallback name in which quotes, backslashes, `%`, control characters (line breaks among them)
/// and anything not ASCII are `_`, and the real name percent-encoded in `filename*`.
fn disposition(kind: &str, name: &str) -> String {
    let fallback: String = name
        .chars()
        .map(|c| {
            // `%` too: some browsers percent-decode the plain `filename`.
            if c.is_ascii() && !c.is_ascii_control() && !matches!(c, '"' | '\\' | '%') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for byte in name.bytes() {
        if is_attr_char(byte) {
            encoded.push(char::from(byte));
        } else {
            // Writing to a string cannot fail.
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    format!("{kind}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// Whether RFC 8187 allows `byte` unescaped in an extended parameter value.
fn is_attr_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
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

    #[test]
    fn plain_name() {
        assert_eq!(
            content_disposition("Budget 2026.xlsx"),
            "attachment; filename=\"Budget 2026.xlsx\"; filename*=UTF-8''Budget%202026.xlsx"
        );
    }

    #[test]
    fn non_ascii_name_gets_a_fallback_and_an_encoding() {
        assert_eq!(
            content_disposition("B\u{fc}dget \u{65e5}\u{672c}.docx"),
            "attachment; filename=\"B_dget __.docx\"; \
             filename*=UTF-8''B%C3%BCdget%20%E6%97%A5%E6%9C%AC.docx"
        );
    }

    #[test]
    fn quotes_backslashes_and_control_characters_cannot_break_out() {
        let header = content_disposition("a\"b\\c\td\u{7f}.xlsx");
        assert_eq!(
            header,
            "attachment; filename=\"a_b_c_d_.xlsx\"; filename*=UTF-8''a%22b%5Cc%09d%7F.xlsx"
        );
        // Whatever the name, the header is one valid header value.
        assert!(HeaderValue::from_str(&header).is_ok());
    }

    #[test]
    fn inline_names_are_cleaned_as_downloads_are() {
        let header = disposition("inline", "Re\"port\r\n\u{e9}t\u{e9}.html");
        assert_eq!(
            header,
            "inline; filename=\"Re_port___t_.html\"; \
             filename*=UTF-8''Re%22port%0D%0A%C3%A9t%C3%A9.html"
        );
        assert!(HeaderValue::from_str(&header).is_ok());
    }

    #[test]
    fn extended_value_keeps_only_the_characters_the_rfc_allows() {
        let header = content_disposition("a;b,c=d'e(f)%.pdf");
        assert!(
            header.starts_with("attachment; filename=\"a;b,c=d'e(f)_.pdf\"; "),
            "{header}"
        );
        assert!(
            header.ends_with("filename*=UTF-8''a%3Bb%2Cc%3Dd%27e%28f%29%25.pdf"),
            "{header}"
        );
    }
}
