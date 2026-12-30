//! The WebSocket endpoint: one connection per browser tab, relaying between the socket and the
//! document's room.

use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use collab_core::ids::{ClientId, DocId, NodeId, UserId};
use collab_text::TextOp;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use protocol::live::{LiveClientMsg, LiveServerMsg, valid_fingerprint};
use protocol::{ClientMsg, FileClientMsg, FileServerMsg, RemovedReason, Resume, ServerMsg};
use records::{Access, Editor};
use time::OffsetDateTime;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use uuid::Uuid;

use crate::AppState;
use crate::api::ApiError;
use crate::api::nodes::seat_access;
use crate::auth::{RoomCaller, SignIn};
use crate::deployment::SameOrigin;
use crate::file_room::{FileCommand, FileLink};
use crate::live_room::{LiveCommand, LiveLink};
use crate::room::{
    AccessChange, Command, ConnId, JoinReply, OUTBOUND_CAPACITY, Outbound, RoomLink,
};
use crate::source_write::SavesTo;
use crate::sync::has_bearer;

/// Largest frame or message accepted from a client; live clients check their frames against the
/// same constant before sending.
const MAX_MESSAGE: usize = protocol::live::MAX_CLIENT_FRAME_BYTES;
/// How long a new connection has to send `Join`.
const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a closing connection waits for the client to answer its close.
const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// How often a join is retried when the room it found was just ending.
const JOIN_ATTEMPTS: usize = 3;
// How long one write to the socket may take is `Config::write_timeout`.

/// Why the relay ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    /// The client left, the room let go of the connection or a socket error ended it.
    Normally,
    /// A write did not finish in time: the client has stopped reading, so nothing more can be
    /// sent to it, not even a close.
    WriteTimedOut,
}

/// Who a connection belongs to and what they may do, decided before the upgrade.
pub(crate) struct Visitor {
    pub(crate) user: UserId,
    pub(crate) sign_in: SignIn,
    /// When the sign-in runs out; the connection closes then.
    pub(crate) expires_at: OffsetDateTime,
    /// The account's name, shown to the others and credited in checkpoints.
    pub(crate) name: String,
    /// What they may do with the document.
    pub(crate) role: Access,
    /// The document's name, which a room opened for this connection stores checkpoints under.
    pub(crate) doc_name: String,
    /// Which mutually exclusive kind of room opens this document.
    pub(crate) kind: RoomKind,
    /// Where the document's saves go: a file of an S3 library saves to its bucket, a file of a
    /// read-and-write SharePoint library to its queue.
    pub(crate) saves: SavesTo,
    /// For a live room of a read-and-write SharePoint library, the library's gate, held shared
    /// until the room has been joined (see [`AppState::library_gate`]).
    pub(crate) opening: std::sync::Mutex<Option<tokio::sync::OwnedRwLockReadGuard<()>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoomKind {
    Text,
    File,
    Live,
}

/// Which room opens a document of `editor`. Only a co-authoring editor (one with a live format:
/// GridCraft, WordCraft, PdfCraft) may use the live room; one-seat editors keep their file
/// session and its whole-file return rule (C22) even when listed. `installed_live` says the
/// installed build of the editor declares a live format; without it the document keeps its file
/// session. A password-protected file (`protected`) keeps its file session too.
pub(crate) fn room_kind(
    live_editors: &[Editor],
    editor: Editor,
    installed_live: bool,
    protected: bool,
) -> RoomKind {
    if crate::editors::live_format_of(editor).is_some()
        && live_editors.contains(&editor)
        && installed_live
        && !protected
    {
        RoomKind::Live
    } else if editor.is_file() {
        RoomKind::File
    } else {
        RoomKind::Text
    }
}

/// [`room_kind`] for `editor` with this server's settings and installed editors. A file of a
/// read-and-write SharePoint, file-share or GitHub library opens as in an ordinary library: a
/// co-authoring editor's file in a live room, which also queues its saves for SharePoint or GitHub
/// (see [`crate::sharepoint_live`]). A file that saves to a bucket or to a read-only SharePoint
/// library (see [`crate::source_write::saves_to`]) never opens in a live room, but in the file
/// session, which saves through the [`crate::source_write::ExternalCheckpointer`]. The document
/// answer and the WebSocket both use [`room_kind_of`], so they never disagree about the session
/// kind.
pub(crate) fn room_kind_for(state: &AppState, editor: Editor, saves: SavesTo) -> RoomKind {
    let installed_live = state
        .editors()
        .get(editor.id())
        .and_then(|manifest| manifest.live_format())
        .is_some();
    match room_kind(&state.config().live_editors, editor, installed_live, false) {
        RoomKind::Live
            if !matches!(
                saves,
                SavesTo::Git
                    | SavesTo::Queued(
                        crate::write_queue::QueueKind::SharePoint
                            | crate::write_queue::QueueKind::FileShare
                            | crate::write_queue::QueueKind::GitHub
                    )
            ) =>
        {
            RoomKind::File
        }
        kind => kind,
    }
}

/// [`room_kind_for`] for the document `doc`: a GitHub file stored with Git LFS (D177) never
/// opens in a live room, whose checkpoints could not be saved, but in the file session with a
/// read-only seat (see [`crate::api::nodes::seat_may_edit`]). A WordCraft document whose stored
/// file is a compound file, as a password-protected one is, opens in the file session too.
///
/// # Errors
/// `503 unavailable` when the records cannot say.
pub(crate) async fn room_kind_of(
    state: &AppState,
    doc: DocId,
    editor: Editor,
    saves: SavesTo,
) -> Result<RoomKind, ApiError> {
    let kind = room_kind_for(state, editor, saves);
    // A password-protected PDF stays one person at a time (PdfCraft design, D527).
    if kind == RoomKind::Live
        && editor == Editor::PdfCraft
        && crate::pdf_probe::current_is_protected(state, doc).await?
    {
        return Ok(RoomKind::File);
    }
    if kind == RoomKind::Live
        && saves == SavesTo::Queued(crate::write_queue::QueueKind::GitHub)
        && crate::github_queue::lfs_file(state.db(), NodeId(doc.0))
            .await
            .map_err(|e| ApiError::unavailable(&e))?
    {
        return Ok(RoomKind::File);
    }
    // A password-protected Word document is edited one person at a time (the owner's ruling):
    // its file session keeps Save working, where a live room could not open it.
    if kind == RoomKind::Live
        && editor == Editor::WordCraft
        && current_compound_file(state, doc, saves).await?
    {
        return Ok(RoomKind::File);
    }
    Ok(kind)
}

/// The first bytes of an OLE compound file.
const COMPOUND_FILE_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// Whether the current version of `doc` is a compound file rather than a zip package. A Word
/// document saved with a password is one, and so is a Word 97-2003 file; WordCraft's live room
/// opens neither. Only the first eight bytes are read.
///
/// A file of a connected library (SharePoint, file share, GitHub) is what the library holds now:
/// its queued write, else the item. Its Git history is brought up to date only when a live room
/// opens, so after the password is taken off in a file session Git still holds the protected
/// version. When those bytes are not held, or cannot be read, Git's current version answers.
async fn current_compound_file(
    state: &AppState,
    doc: DocId,
    saves: SavesTo,
) -> Result<bool, ApiError> {
    if staged_kind(saves).is_some()
        && let Some(start) = held_start(state, doc).await
    {
        return Ok(is_compound_file(&start));
    }
    stored_compound_file(state, doc).await
}

/// The first eight bytes a connected library's file holds now, when they are in the content
/// store; `None` otherwise (a failure is logged).
async fn held_start(state: &AppState, doc: DocId) -> Option<Vec<u8>> {
    let blob = match crate::sharepoint_live::held_current_blob(state, NodeId(doc.0)).await {
        Ok(blob) => blob?,
        Err(error) => {
            eprintln!(
                "sharecraft-server: the held bytes of document {} could not be looked up: {error}",
                doc.0
            );
            return None;
        }
    };
    let blobs = std::sync::Arc::clone(state.blobs());
    let read = tokio::task::spawn_blocking(move || {
        let Some(file) = blobs
            .store()
            .open_blob(&blob.sha256)
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let mut start = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(file, 8), &mut start)
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(Some(start))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|read| read);
    read.unwrap_or_else(|error| {
        eprintln!(
            "sharecraft-server: the held bytes of document {} could not be read: {error}",
            doc.0
        );
        None
    })
}

/// Whether Git's current version of `doc` is a compound file.
async fn stored_compound_file(state: &AppState, doc: DocId) -> Result<bool, ApiError> {
    let Some(stored) = crate::api::content::blocking(state, move |store| store.load(doc)).await?
    else {
        return Ok(false);
    };
    let start =
        crate::api::content::read_start(state, &stored.revision, &stored.content, 8).await?;
    Ok(is_compound_file(&start))
}

fn is_compound_file(start: &[u8]) -> bool {
    start.starts_with(&COMPOUND_FILE_MAGIC)
}

/// The queue kind of `saves` when a live room of it stages its checkpoints for the queue
/// (SharePoint, file share, GitHub; see [`crate::sharepoint_live::LiveStager`]). Every kind a live
/// room opens for stages: a room whose checkpoints stayed in Git would never reach the store.
pub(crate) fn staged_kind(saves: SavesTo) -> Option<crate::write_queue::QueueKind> {
    match saves {
        SavesTo::Queued(kind) => Some(kind),
        _ => None,
    }
}

/// `GET /ws/docs/{doc_id}`: upgrades to a WebSocket connected to that document: its text room,
/// or its file session when the document is a file. The caller is the signed-in person (`401`
/// without a session), from a page of this server, or desktop GridCraft with a room pass of this
/// document (`403` for another's; `409 not_live` when it no longer opens in a live room), which
/// sends no `Origin`. The caller needs a role on the document; a document that does not exist and one
/// they have no role on are both `404`. A document whose current version the malware scanner
/// holds is `423 held {scan}`. Any query string, such as the `name` older pages send, is
/// ignored. A file of a library connected to a source opens read-only for everyone (see
/// [`crate::api::nodes::read_only_seat`]): it is kept in step with its repository.
pub(crate) async fn upgrade(
    State(state): State<AppState>,
    Path(doc_id): Path<String>,
    same_origin: Option<axum::Extension<SameOrigin>>,
    headers: HeaderMap,
    caller: Result<RoomCaller, ApiError>,
    ws: WebSocketUpgrade,
) -> Response {
    // A browser cannot set `Authorization` on a WebSocket, and a bearer request never has its
    // cookies read, so only a session needs the origin rule.
    if !has_bearer(&headers) && !same_origin.is_some_and(|s| s.0.0) {
        return (
            StatusCode::FORBIDDEN,
            "only same-origin connections are allowed",
        )
            .into_response();
    }
    let Ok(id) = Uuid::parse_str(&doc_id) else {
        return (StatusCode::BAD_REQUEST, "invalid document id").into_response();
    };
    let doc = DocId(id);
    let visitor = match visitor(&state, caller, doc).await {
        Ok(visitor) => visitor,
        Err(e) => return e.into_response(),
    };
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |socket| connection(state, doc, visitor, socket))
}

/// The caller with their role on `doc` and the document's name.
async fn visitor(
    state: &AppState,
    caller: Result<RoomCaller, ApiError>,
    doc: DocId,
) -> Result<Visitor, ApiError> {
    let caller = caller?;
    caller.admits(doc)?;
    let db = state.db();
    let role = db
        .doc_access(caller.user.id, doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let role = seat_access(db, doc, role).await.ok_or(ApiError::NotFound)?;
    let document = db
        .document(doc)
        .await
        .map_err(|e| ApiError::unavailable(&e))?
        .ok_or(ApiError::NotFound)?;
    // A file no editor opens has no session to join.
    if document.editor == Editor::Other {
        return Err(ApiError::BadRequest);
    }
    // Content the malware scanner holds is neither opened in an editor nor loaded into a room.
    if let Some(scan) = crate::scan::held_state(state, doc).await? {
        return Err(ApiError::Held(scan));
    }
    let mut saves = crate::source_write::saves_to(state, doc).await?;
    let mut opening = None;
    if room_kind_for(state, document.editor, saves) == RoomKind::Live
        && staged_kind(saves).is_some()
        && let Some(library) = db
            .source_library_of(NodeId(doc.0))
            .await
            .map_err(|e| ApiError::unavailable(&e))?
    {
        // Held until the room is registered, so the library is not switched to read-only in
        // between (see `source_switch::to_read_only`); where the file saves is read again
        // under it.
        opening = Some(state.library_gate(library).read_owned().await);
        saves = crate::source_write::saves_to(state, doc).await?;
    }
    let kind = room_kind_of(state, doc, document.editor, saves).await?;
    // A pass opens a live room and nothing else.
    if caller.pass_doc.is_some() && kind != RoomKind::Live {
        return Err(ApiError::NotLive);
    }
    if kind == RoomKind::Live
        && let Some(queued) = staged_kind(saves)
    {
        // The room opens on the held bytes, brought into its Git history first; bytes not held
        // while SharePoint is away give the usual offline answer.
        crate::sharepoint_live::align_base(state, doc, queued).await?;
        // GitHub: someone is in the room again, so its cadence counts again (D178). A late
        // checkpoint of an emptied room does not: its save still goes at the next turn.
        if queued == crate::write_queue::QueueKind::GitHub {
            crate::github_queue::room_active(NodeId(doc.0));
        }
    }
    Ok(Visitor {
        user: caller.user.id,
        sign_in: caller.sign_in,
        expires_at: caller.expires_at,
        name: caller.user.name,
        role,
        kind,
        doc_name: document.name,
        saves,
        opening: std::sync::Mutex::new(opening),
    })
}

type Sink = SplitSink<WebSocket, Message>;
type Stream = SplitStream<WebSocket>;

async fn connection(state: AppState, doc: DocId, visitor: Visitor, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let limit = state.config().write_timeout;
    // The queue of a connection removed right after its join: never read, so that nothing the
    // room queued for it (its snapshot or seat token above all) reaches the client. Kept until
    // the connection ends, so the room sees it open while it removes the member.
    let mut unread = None;
    let mut session = Session {
        state: &state,
        doc,
        visitor: &visitor,
        sink: &mut sink,
        stream: &mut stream,
        unread: &mut unread,
        limit,
    };
    // The first data message must be the right kind of `Join`; anything else closes.
    let stalled = match (first_text(session.stream).await, visitor.kind) {
        (Some(first), RoomKind::File) => file_session(&mut session, &first).await,
        (Some(first), RoomKind::Live) => live_session(&mut session, &first).await,
        (Some(first), RoomKind::Text) => text_session(&mut session, &first).await,
        (None, _) => false,
    };
    if stalled {
        // The client is not reading, so a close would wait as long as the frame that timed
        // out, and the client is not going to answer it. The socket closes as it is dropped.
        return;
    }
    // The client may already be gone; there is nothing more to do either way.
    let _ = tokio::time::timeout(limit, sink.send(Message::Close(None))).await;
    // Read until the client answers the close. Frames it sent meanwhile are then consumed: left
    // unread, they make the transport reset the connection, which can discard the frames just
    // written to the client, such as `Removed`.
    let _ = tokio::time::timeout(CLOSE_WAIT, async {
        while let Some(Ok(frame)) = stream.next().await {
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

/// One connection, from its first message until it is closed.
struct Session<'a> {
    state: &'a AppState,
    doc: DocId,
    visitor: &'a Visitor,
    sink: &'a mut Sink,
    stream: &'a mut Stream,
    /// Where a connection removed right after its join keeps its unread queue.
    unread: &'a mut Option<mpsc::Receiver<Outbound>>,
    /// How long one write to the socket may take.
    limit: Duration,
}

/// Waits for the first data message. `None` closes the connection.
async fn first_text(stream: &mut Stream) -> Option<String> {
    let deadline = tokio::time::Instant::now() + JOIN_TIMEOUT;
    loop {
        let frame = tokio::time::timeout_at(deadline, stream.next())
            .await
            .ok()?;
        match frame? {
            Ok(Message::Text(text)) => return Some(text.as_str().to_owned()),
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            Ok(Message::Binary(_) | Message::Close(_)) | Err(_) => return None,
        }
    }
}

/// A text client's `Join`, if `text` is one. A file client's `Join`, which names no `resume`,
/// is the wrong kind of client for a text document.
fn text_join(text: &str) -> Option<(ClientId, Option<Resume>)> {
    if serde_json::from_str::<FileClientMsg>(text).is_ok() {
        return None;
    }
    match serde_json::from_str::<ClientMsg<TextOp>>(text) {
        Ok(ClientMsg::Join { client, resume }) => Some((client, resume)),
        _ => None,
    }
}

/// A text document's connection: joins its room with `first`, which must be a text client's
/// `Join`, and relays until the connection ends. Returns whether a write timed out.
async fn text_session(s: &mut Session<'_>, first: &str) -> bool {
    let Some((client, resume)) = text_join(first) else {
        return false;
    };
    let conn = s.state.next_conn();
    let Some((room, out_rx)) = join_room(s.state, s.doc, conn, client, s.visitor, resume).await
    else {
        return false;
    };
    let stalled = match recheck_after_join(s.state, s.doc, &room.access, s.visitor).await {
        Recheck::Keep => {
            let read = |text: &str| match serde_json::from_str::<ClientMsg<TextOp>>(text) {
                Ok(ClientMsg::Submit { op_id, base, op }) => Some(Command::Submit {
                    conn,
                    client,
                    op_id,
                    base,
                    op,
                }),
                Ok(ClientMsg::Cursor { at }) => Some(Command::Cursor { conn, client, at }),
                // A second `Join` on one socket, or anything unparseable.
                Ok(ClientMsg::Join { .. }) | Err(_) => None,
            };
            let ended = relay(s, &room.commands, &room.access, out_rx, |text: &str| {
                Read::from(read(text))
            })
            .await;
            ended == Ended::WriteTimedOut
        }
        Recheck::Removed(reason) => {
            *s.unread = Some(out_rx);
            write_removed(s, &ServerMsg::<TextOp>::Removed { reason }).await
        }
        // Nothing queued is written; the page reconnects and is checked again.
        Recheck::Unavailable => {
            drop(out_rx);
            false
        }
    };
    // The room ignores this if it already dropped or replaced the connection.
    let _ = room.commands.send(Command::Leave { conn, client }).await;
    stalled
}

/// A file document's connection: joins its file session with `first`, which must be a file
/// client's `Join`, confirms the join once access is checked again, and relays until the
/// connection ends. A file client sends nothing after
/// its `Join`. Returns whether a write timed out.
async fn file_session(s: &mut Session<'_>, first: &str) -> bool {
    let Ok(FileClientMsg::Join { client }) = serde_json::from_str::<FileClientMsg>(first) else {
        return false;
    };
    let conn = s.state.next_conn();
    let Some((room, out_rx)) = join_file_room(s.state, s.doc, conn, client, s.visitor).await else {
        return false;
    };
    let stalled = match recheck_after_join(s.state, s.doc, &room.access, s.visitor).await {
        // Only now is the connection let in: it is sent `Joined` and may take the seat. One
        // whose access ended meanwhile never was, and nobody saw it come and go.
        Recheck::Keep => match room
            .commands
            .send(FileCommand::Confirm { conn, client })
            .await
        {
            Ok(()) => {
                let ended = relay(s, &room.commands, &room.access, out_rx, |_| Read::End).await;
                ended == Ended::WriteTimedOut
            }
            // The session ended meanwhile; the page joins again.
            Err(_) => false,
        },
        Recheck::Removed(reason) => {
            *s.unread = Some(out_rx);
            write_removed(s, &FileServerMsg::Removed { reason }).await
        }
        Recheck::Unavailable => {
            drop(out_rx);
            false
        }
    };
    let _ = room
        .commands
        .send(FileCommand::Leave { conn, client })
        .await;
    stalled
}

/// Lets go of the library's gate, if the connection holds it (see [`Visitor::opening`]).
fn release_opening(visitor: &Visitor) {
    drop(
        visitor
            .opening
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(),
    );
}

/// A live document's connection. The first frame must be `live_join`; every later live frame
/// maps one-to-one to a room command. A dropped socket keeps its place until expiry.
async fn live_session(s: &mut Session<'_>, first: &str) -> bool {
    let Ok(LiveClientMsg::LiveJoin {
        client,
        protocol,
        format,
        resume,
        seen,
        can_checkpoint,
        build,
        returning_through,
        engine,
    }) = serde_json::from_str::<LiveClientMsg>(first)
    else {
        return false;
    };
    // The rule reads the format this client claims. That is enough: a room whose format is set
    // answers any other claim `Incompatible`, and a room without one takes the first claim as
    // its format, which any client may already do. Keep the room's own format check.
    if crate::live_room::build_refused(&format, build, engine.as_deref()) {
        release_opening(s.visitor);
        return write_removed(s, &LiveServerMsg::BuildRefused { build }).await;
    }
    let conn = s.state.next_conn();
    let joined = join_live_room(
        s.state,
        s.doc,
        conn,
        client,
        s.visitor,
        LiveJoinFields {
            protocol,
            format,
            resume,
            seen,
            can_checkpoint,
            build,
            returning_through,
            engine,
        },
    )
    .await;
    // The room is registered now (or the join failed): a switch to read-only sees it.
    release_opening(s.visitor);
    let (room, out_rx) = match joined {
        Ok(joined) => joined,
        // The room may have said why, in one last frame.
        Err(Some(mut refusal)) => {
            return match refusal.try_recv() {
                Ok(frame) => matches!(
                    write(s.sink, frame, s.limit).await,
                    Err(WriteError::TimedOut)
                ),
                Err(_) => false,
            };
        }
        Err(None) => return false,
    };
    let stalled = match recheck_after_join(s.state, s.doc, &room.access, s.visitor).await {
        Recheck::Keep => {
            let read = |text: &str| -> Read<LiveCommand> {
                Read::from(match serde_json::from_str::<LiveClientMsg>(text) {
                    Ok(LiveClientMsg::Entry {
                        local,
                        seen,
                        format,
                        payload,
                    }) => Some(LiveCommand::Entry {
                        conn,
                        client,
                        local,
                        seen,
                        format,
                        payload,
                    }),
                    Ok(LiveClientMsg::Heartbeat { seen }) => {
                        Some(LiveCommand::Heartbeat { conn, client, seen })
                    }
                    Ok(LiveClientMsg::Report { seq }) => {
                        Some(LiveCommand::Report { conn, client, seq })
                    }
                    Ok(LiveClientMsg::Fingerprint { at, entered }) => {
                        if !valid_fingerprint(&entered) {
                            return Read::End;
                        }
                        Some(LiveCommand::Fingerprint {
                            conn,
                            client,
                            at,
                            entered,
                        })
                    }
                    Ok(LiveClientMsg::CheckpointFailed { ticket }) => {
                        Some(LiveCommand::CheckpointFailed {
                            conn,
                            client,
                            ticket,
                        })
                    }
                    // The upload itself says the bytes are ready.
                    Ok(LiveClientMsg::CheckpointReady { .. }) => None,
                    // An oversized note is dropped here, keeping the connection; the room checks
                    // the rate.
                    Ok(LiveClientMsg::Presence { payload }) => {
                        if payload.len() > protocol::live::MAX_PRESENCE_BYTES {
                            return Read::Skip;
                        }
                        Some(LiveCommand::Presence {
                            conn,
                            client,
                            payload,
                        })
                    }
                    Ok(LiveClientMsg::Resync) => Some(LiveCommand::Resync { conn, client }),
                    Ok(LiveClientMsg::Leave) => Some(LiveCommand::Leave { conn, client }),
                    Ok(LiveClientMsg::LiveJoin { .. }) | Err(_) => None,
                })
            };
            relay(s, &room.commands, &room.access, out_rx, read).await == Ended::WriteTimedOut
        }
        Recheck::Removed(reason) => {
            *s.unread = Some(out_rx);
            write_removed(s, &LiveServerMsg::Removed { reason }).await
        }
        Recheck::Unavailable => {
            drop(out_rx);
            false
        }
    };
    let _ = room
        .commands
        .send(LiveCommand::Disconnected { conn, client })
        .await;
    stalled
}

/// Writes the one `Removed` frame a connection removed right after its join gets. Returns
/// whether the write timed out.
async fn write_removed(s: &mut Session<'_>, removed: &impl serde::Serialize) -> bool {
    match serde_json::to_string(removed) {
        Ok(frame) => matches!(
            write(s.sink, Outbound::One(frame.into()), s.limit).await,
            Err(WriteError::TimedOut)
        ),
        Err(_) => false,
    }
}

/// Joins a room, opening a fresh one (with `open`) if the one found was just ending. `join`
/// makes the join command from the connection's queue and the slot for the room's answer;
/// `commands` is the room's command channel. A refused join gives back the queue, which holds
/// any frame the room answered with.
async fn join_with<L, C>(
    open: impl Fn() -> L,
    commands: impl Fn(&L) -> &mpsc::Sender<C>,
    join: impl Fn(mpsc::Sender<Outbound>, oneshot::Sender<JoinReply>) -> C,
) -> Result<(L, mpsc::Receiver<Outbound>), Option<mpsc::Receiver<Outbound>>> {
    for _ in 0..JOIN_ATTEMPTS {
        let room = open();
        let (tx, out_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (accepted, was_accepted) = oneshot::channel();
        if commands(&room).send(join(tx, accepted)).await.is_err() {
            continue;
        }
        match was_accepted.await {
            Ok(JoinReply::Accepted) => return Ok((room, out_rx)),
            Ok(JoinReply::Refused) => return Err(Some(out_rx)),
            // The room ended before handling the join.
            Err(_) => {}
        }
    }
    Err(None)
}

/// Joins the document's text room.
async fn join_room(
    state: &AppState,
    doc: DocId,
    conn: ConnId,
    client: ClientId,
    visitor: &Visitor,
    resume: Option<Resume>,
) -> Option<(RoomLink, mpsc::Receiver<Outbound>)> {
    // Only a live room takes a room pass (see [`visitor()`]).
    let SignIn::Session(session) = visitor.sign_in else {
        return None;
    };
    join_with(
        || state.open_room(doc, visitor.doc_name.clone()),
        |room| &room.commands,
        |tx, accepted| Command::Join {
            conn,
            client,
            user: visitor.user,
            session,
            name: visitor.name.clone(),
            role: visitor.role.clone(),
            resume,
            tx,
            accepted,
        },
    )
    .await
    .ok()
}

/// Joins the document's file session; the join waits there until confirmed.
async fn join_file_room(
    state: &AppState,
    doc: DocId,
    conn: ConnId,
    client: ClientId,
    visitor: &Visitor,
) -> Option<(FileLink, mpsc::Receiver<Outbound>)> {
    let SignIn::Session(session) = visitor.sign_in else {
        return None;
    };
    join_with(
        || state.open_file_room(doc, visitor.doc_name.clone(), visitor.saves),
        |room| &room.commands,
        |tx, accepted| FileCommand::Join {
            conn,
            client,
            user: visitor.user,
            session,
            name: visitor.name.clone(),
            role: visitor.role.clone(),
            tx,
            accepted,
        },
    )
    .await
    .ok()
}

/// What a `live_join` frame asks for, besides its client.
struct LiveJoinFields {
    protocol: u32,
    format: String,
    resume: Option<protocol::live::LiveResume>,
    seen: Option<collab_core::ids::Seq>,
    can_checkpoint: bool,
    build: protocol::live::LiveBuild,
    returning_through: Option<protocol::live::LocalNo>,
    engine: Option<String>,
}

async fn join_live_room(
    state: &AppState,
    doc: DocId,
    conn: ConnId,
    client: ClientId,
    visitor: &Visitor,
    join: LiveJoinFields,
) -> Result<(LiveLink, mpsc::Receiver<Outbound>), Option<mpsc::Receiver<Outbound>>> {
    let LiveJoinFields {
        protocol,
        format,
        resume,
        seen,
        can_checkpoint,
        build,
        returning_through,
        engine,
    } = join;
    join_with(
        || state.open_live_room(doc, visitor.saves),
        |room| &room.commands,
        |tx, accepted| LiveCommand::Join {
            conn,
            client,
            user: visitor.user,
            sign_in: visitor.sign_in,
            name: visitor.name.clone(),
            role: visitor.role.clone(),
            protocol,
            format: format.clone(),
            resume,
            seen,
            can_checkpoint,
            build,
            returning_through,
            engine: engine.clone(),
            tx,
            accepted,
        },
    )
    .await
}

/// Closes the gap between the access check before the upgrade and the room accepting the
/// join: access may have ended in between, and the hooks that tell rooms about it may have run
/// before this connection was a member. Reads the sign-in (the session, or the PC key of a room
/// pass) and the role again; a sign-in that has ended removes its connections (`Removed { signed_out }`, or `account_disabled` for every
/// connection of the account when that is why), and a role that differs is handed to the room
/// (through `access`, its access channel) as an access change, which removes or adjusts every
/// connection of that person. The role is read and sent under the document's access lock, like
/// the API's changes, so the room hears the readings in database order.
///
/// A room opened for this connection stores revisions under the name read before the upgrade;
/// a rename written meanwhile may have found no room to tell. So the document's name is read
/// again too, and the room told if it differs.
///
/// Says whether the connection stays, was removed (the room has been told), or could not be
/// checked because the records could not be read; it then leaves quietly, and the page
/// reconnects and is checked again.
async fn recheck_after_join(
    state: &AppState,
    doc: DocId,
    access: &mpsc::UnboundedSender<AccessChange>,
    visitor: &Visitor,
) -> Recheck {
    let _in_order = state.rooms().order_access(doc).await;
    let db = state.db();
    match db.document(doc).await {
        Ok(Some(document)) if document.name != visitor.doc_name => {
            let _ = access.send(AccessChange::Renamed {
                name: document.name,
            });
        }
        Ok(_) => {}
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return Recheck::Unavailable;
        }
    }
    let live = match visitor.sign_in {
        SignIn::Session(session) => db.session_by_id(session).await.map(|s| s.is_some()),
        SignIn::DeviceKey(key) => db
            .device_key_by_id(key, OffsetDateTime::now_utc())
            .await
            .map(|k| k.is_some()),
    };
    let change = match live {
        Ok(false) => match db.user(visitor.user).await {
            Ok(Some(user)) if user.disabled => Some(AccessChange::RemoveUser { user: user.id }),
            Ok(_) => Some(AccessChange::end(visitor.sign_in)),
            Err(e) => {
                eprintln!("sharecraft-server: database failure: {e}");
                return Recheck::Unavailable;
            }
        },
        Ok(true) => match db.doc_access(visitor.user, doc).await {
            Ok(role) => match seat_access(db, doc, role).await {
                role if role.as_ref() == Some(&visitor.role) => None,
                None if is_deleted(state, doc).await => Some(AccessChange::Deleted),
                role => Some(AccessChange::SetAccess {
                    user: visitor.user,
                    role,
                }),
            },
            Err(e) => {
                eprintln!("sharecraft-server: database failure: {e}");
                return Recheck::Unavailable;
            }
        },
        Err(e) => {
            eprintln!("sharecraft-server: database failure: {e}");
            return Recheck::Unavailable;
        }
    };
    let Some(change) = change else {
        return Recheck::Keep;
    };
    let outcome = match change {
        AccessChange::RemoveUser { .. } => Recheck::Removed(RemovedReason::AccountDisabled),
        AccessChange::EndSession { .. } | AccessChange::EndDeviceKey { .. } => {
            Recheck::Removed(RemovedReason::SignedOut)
        }
        AccessChange::SetAccess { role: None, .. } => {
            Recheck::Removed(RemovedReason::AccessRevoked)
        }
        AccessChange::Deleted => Recheck::Removed(RemovedReason::Deleted),
        AccessChange::Ended { reason } => Recheck::Removed(reason),
        AccessChange::SetAccess { role: Some(_), .. }
        | AccessChange::Renamed { .. }
        | AccessChange::ConnectedUsers { .. } => Recheck::Keep,
    };
    // The room drops the member and records the removal. A room that has ended has dropped
    // this connection already.
    let _ = access.send(change);
    outcome
}

/// Whether the node of `doc` is deleted. A database failure counts as not deleted: the caller
/// then removes the connection as one whose access ended.
async fn is_deleted(state: &AppState, doc: DocId) -> bool {
    matches!(state.db().node(doc.into()).await, Ok(Some(node)) if node.deleted)
}

/// What [`recheck_after_join`] decided about a connection.
enum Recheck {
    /// Access is unchanged, or changed but not ended: the connection carries on.
    Keep,
    /// Access has ended: the connection gets this one `Removed` frame and nothing else.
    Removed(RemovedReason),
    /// The records could not be read.
    Unavailable,
}

/// When and how a connection's sign-in runs out.
struct Ending {
    sign_in: SignIn,
    /// `None`: too far ahead to wait for.
    at: Option<Instant>,
}

/// The moment `expires_at` arrives, measured from `now`: at once if it has passed, `None` if it
/// lies further ahead than a timer can represent.
fn deadline(expires_at: OffsetDateTime, now: OffsetDateTime) -> Option<Instant> {
    let left = std::time::Duration::try_from(expires_at - now).unwrap_or(Duration::ZERO);
    Instant::now().checked_add(left)
}

/// Moves frames between the socket and the room until either side ends the connection. Each
/// text message is turned into a command for the room by `read`; one it turns into nothing
/// ends the connection. When the sign-in expires, asks the room (through `access`) to end its
/// connections; the room then queues `Removed { signed_out }` and lets go, which ends
/// this loop once the frame is written. Each write has the session's limit to finish.
/// What one text frame from the client does.
enum Read<C> {
    /// It goes to the room.
    Send(C),
    /// It is dropped; the connection stays.
    Skip,
    /// It ends the connection.
    End,
}

impl<C> From<Option<C>> for Read<C> {
    fn from(command: Option<C>) -> Self {
        command.map_or(Read::End, Read::Send)
    }
}

async fn relay<C>(
    s: &mut Session<'_>,
    commands: &mpsc::Sender<C>,
    access: &mpsc::UnboundedSender<AccessChange>,
    mut out_rx: mpsc::Receiver<Outbound>,
    read: impl Fn(&str) -> Read<C>,
) -> Ended {
    let mut ends = Ending {
        sign_in: s.visitor.sign_in,
        at: deadline(s.visitor.expires_at, OffsetDateTime::now_utc()),
    };
    // A ping now and then, so that a quiet connection (one person reading, or a one-seat editor
    // between saves) never looks idle to the HTTPS listener or a proxy in front.
    let every = ping_every(s.state.config().ws_ping_every);
    let now = Instant::now();
    let mut ping = tokio::time::interval_at(now.checked_add(every).unwrap_or(now), every);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ping.tick() => {
                match tokio::time::timeout(s.limit, s.sink.send(Message::Ping(Default::default())))
                    .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return Ended::Normally,
                    Err(_) => return Ended::WriteTimedOut,
                }
            }
            out = out_rx.recv() => {
                // `None`: the room dropped, replaced or removed this connection, after every
                // frame it queued (such as `Removed`) has been written.
                let Some(out) = out else { return Ended::Normally };
                match write(s.sink, out, s.limit).await {
                    Ok(()) => {}
                    Err(WriteError::TimedOut) => return Ended::WriteTimedOut,
                    Err(WriteError::Socket) => return Ended::Normally,
                }
            }
            () = sleep_until(ends.at) => {
                ends.at = None;
                if access.send(AccessChange::end(ends.sign_in)).is_err() {
                    return Ended::Normally;
                }
            }
            frame = s.stream.next() => {
                let cmd = match frame {
                    Some(Ok(Message::Text(text))) => match read(text.as_str()) {
                        Read::Send(cmd) => cmd,
                        Read::Skip => continue,
                        Read::End => return Ended::Normally,
                    },
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    // Binary frames, close, oversized frames and transport errors.
                    Some(Ok(Message::Binary(_) | Message::Close(_)) | Err(_)) | None => {
                        return Ended::Normally;
                    }
                };
                if commands.send(cmd).await.is_err() {
                    return Ended::Normally;
                }
            }
        }
    }
}

/// Waits until `at`; never ready when there is nothing to wait for.
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Why a frame could not be written.
enum WriteError {
    /// The socket did not take the frame within the time allowed.
    TimedOut,
    /// The socket failed.
    Socket,
}

/// Writes `out` to the socket. Each step (a frame, the final flush) has `limit` to
/// finish, so a client that stopped reading cannot hold this task, and with it a place in the
/// room, forever.
async fn write(sink: &mut Sink, out: Outbound, limit: Duration) -> Result<(), WriteError> {
    async fn step(
        limit: Duration,
        done: impl std::future::Future<Output = Result<(), axum::Error>>,
    ) -> Result<(), WriteError> {
        match tokio::time::timeout(limit, done).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(WriteError::Socket),
            Err(_) => Err(WriteError::TimedOut),
        }
    }
    match out {
        Outbound::One(frame) => step(limit, sink.send(Message::Text(frame))).await,
        Outbound::Many(frames) => {
            for frame in frames {
                step(limit, sink.feed(Message::Text(frame))).await?;
            }
            step(limit, sink.flush()).await
        }
    }
}

/// How often a WebSocket is pinged, from the configured `every`: at least every 10 ms apart and
/// at most a day, so the first ping's time cannot pass what an `Instant` holds (final review
/// I2, S4 item 5).
fn ping_every(every: Duration) -> Duration {
    every.clamp(Duration::from_millis(10), Duration::from_secs(24 * 60 * 60))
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
    fn ping_interval_is_kept_within_bounds() {
        assert_eq!(ping_every(Duration::ZERO), Duration::from_millis(10));
        assert_eq!(ping_every(Duration::from_secs(30)), Duration::from_secs(30));
        assert_eq!(ping_every(Duration::MAX), Duration::from_secs(86_400));
        // The first ping of the longest interval can be set.
        assert!(
            Instant::now()
                .checked_add(ping_every(Duration::MAX))
                .is_some()
        );
    }

    /// One-seat editors keep their whole-file seat and its version-on-top return (C22): even
    /// listed as live editors they never reach the live room or its return path.
    #[test]
    fn one_seat_return_remains_the_file_session_rule() {
        let all = Editor::ALL.to_vec();
        assert_eq!(
            room_kind(&all, Editor::SolidCraft, true, false),
            RoomKind::File
        );
        for editor in [Editor::GridCraft, Editor::WordCraft] {
            assert_eq!(
                room_kind(&all, editor, true, false),
                RoomKind::Live,
                "{editor:?}"
            );
            assert_eq!(room_kind(&[], editor, true, false), RoomKind::File);
            assert_eq!(room_kind(&all, editor, false, false), RoomKind::File);
        }
        assert_eq!(room_kind(&all, Editor::Text, true, false), RoomKind::Text);
    }

    #[test]
    fn pdfcraft_is_live_when_listed() {
        let all = Editor::ALL.to_vec();
        assert_eq!(
            room_kind(&all, Editor::PdfCraft, true, false),
            RoomKind::Live
        );
        assert_eq!(
            room_kind(&[Editor::GridCraft], Editor::PdfCraft, true, false),
            RoomKind::File
        );
        assert_eq!(
            room_kind(&all, Editor::PdfCraft, false, false),
            RoomKind::File
        );
    }

    #[test]
    fn protected_pdf_gets_file_session() {
        let all = Editor::ALL.to_vec();
        assert_eq!(
            room_kind(&all, Editor::PdfCraft, true, true),
            RoomKind::File
        );
    }

    #[test]
    fn wordcraft_opens_live_only_when_switched_on_and_its_build_is_live() {
        let on = [Editor::WordCraft];
        assert_eq!(
            room_kind(&on, Editor::WordCraft, true, false),
            RoomKind::Live
        );
        assert_eq!(
            room_kind(&on, Editor::WordCraft, false, false),
            RoomKind::File
        );
        assert_eq!(
            room_kind(&[], Editor::WordCraft, true, false),
            RoomKind::File
        );
    }

    #[test]
    fn gridcraft_switch_does_not_make_wordcraft_live() {
        let on = [Editor::GridCraft];
        assert_eq!(
            room_kind(&on, Editor::WordCraft, true, false),
            RoomKind::File
        );
        assert_eq!(
            room_kind(&[Editor::WordCraft], Editor::GridCraft, true, false),
            RoomKind::File
        );
    }

    #[test]
    fn session_end_becomes_a_timer_deadline() {
        let now = OffsetDateTime::now_utc();
        let before = Instant::now();
        // Already over: at once.
        let past = deadline(now - time::Duration::hours(1), now).unwrap();
        assert!(past <= Instant::now());
        // Ahead: that far from now.
        let soon = deadline(now + time::Duration::seconds(90), now).unwrap();
        assert!(soon >= before + Duration::from_secs(90));
        assert!(soon <= Instant::now() + Duration::from_secs(90));
        // As far ahead as a date goes: no overflow, whatever the platform's clock can hold.
        let far = OffsetDateTime::new_utc(
            time::Date::from_calendar_date(9999, time::Month::December, 31).unwrap(),
            time::Time::MIDNIGHT,
        );
        if let Some(at) = deadline(far, now) {
            assert!(at > soon);
        }
    }
}
