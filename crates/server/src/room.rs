//! One room per open document: a single task owns the document's change log and everyone
//! connected to it, and receives commands from the connections over a channel.
//!
//! The room loads its document when it opens and writes checkpoints while it runs (see
//! [`Schedule`]). When the last participant leaves it saves at once, then stays open for a
//! grace period so a browser that reconnects resumes where it left off. It ends once nobody
//! has been connected for the grace period and everything is saved (or saving was given up).
//! If a checkpoint finds the document saved from elsewhere, the room is in conflict: it saves
//! nothing more, refuses every change, and ends as soon as it is empty.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::extract::ws::Utf8Bytes;
use collab_core::document::Submitted;
use collab_core::ids::{ClientId, DocId, OpId, Seq, SessionId, UserId};
use collab_core::server_log::ServerLog;
use collab_text::{TextDoc, TextOp};
use protocol::{Participant, RemovedReason, Resume, RoomEpoch, SaveState, ServerMsg};
use records::{Access, Db, NewEvent, Origin};
use revisions::{Author, Outcome, RevisionId};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

use crate::auth::SignIn;
use crate::blobs::{Blobs, write_claimed};
use crate::checkpoint::{Checkpointer, Finished, SaveJob, Schedule, Timing, WriteError};
use crate::events::{EventSink, error_text};
use crate::file_room::{self, FileLink};
use crate::live_room::{self, LiveLink, LiveTiming};
use crate::members::{self, AccessRules, Admission, Frames, Member, Members};
use crate::projection::Recorder;

/// Identifies one WebSocket connection, so a replaced connection's late messages are ignored.
pub(crate) type ConnId = u64;

/// Messages a room queues for one connection's writer. Its `Debug` form leaves the frames out:
/// a frame can carry document text or a seat token.
#[derive(Clone)]
pub(crate) enum Outbound {
    /// One frame.
    One(Utf8Bytes),
    /// Several frames that must arrive together and in order (a join and its catch-up).
    Many(Vec<Utf8Bytes>),
}

impl std::fmt::Debug for Outbound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outbound::One(_) => f.write_str("One(<frame>)"),
            Outbound::Many(frames) => write!(f, "Many(<{} frames>)", frames.len()),
        }
    }
}

/// Frames queued per connection before the room gives up on it.
pub(crate) const OUTBOUND_CAPACITY: usize = 256;
/// Commands queued for a room before connections wait to send more.
const COMMAND_CAPACITY: usize = 1024;
/// Largest cursor position relayed; anything larger is dropped.
const MAX_CURSOR: usize = 10_000_000;
/// Log entries kept behind the last checkpoint, so a client that drops briefly can still
/// resume (and keep its unconfirmed typing) instead of being reset.
const KEPT_ENTRIES: u64 = 1000;
/// Name credited when an account's name is not one the revision store accepts.
const DEFAULT_NAME: &str = "Guest";
/// Why a `Submit` from someone who may not edit is refused.
const READ_ONLY: &str = "read_only";
/// Why a `Submit` is refused once the document was saved from elsewhere.
const CONFLICT: &str = "conflict";

/// How a room answers a join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JoinReply {
    /// The connection is in the room.
    Accepted,
    /// The room could not load its document, or the client id belongs to another account;
    /// the connection should close.
    Refused,
}

/// What a connection asks of its room.
#[derive(Debug)]
pub(crate) enum Command {
    /// Enter the room, replacing any connection with the same client id. The connection has
    /// looked up who is joining and their access to the document.
    Join {
        conn: ConnId,
        client: ClientId,
        user: UserId,
        session: SessionId,
        /// The account's name.
        name: String,
        role: Access,
        resume: Option<Resume>,
        tx: mpsc::Sender<Outbound>,
        /// Answered once the join is handled; dropped if the room ended first, in which case
        /// the connection asks again.
        accepted: oneshot::Sender<JoinReply>,
    },
    /// Propose a change.
    Submit {
        conn: ConnId,
        client: ClientId,
        op_id: OpId,
        base: Seq,
        op: TextOp,
    },
    /// Move or hide the cursor.
    Cursor {
        conn: ConnId,
        client: ClientId,
        at: Option<usize>,
    },
    /// The connection ended.
    Leave { conn: ConnId, client: ClientId },
}

/// A change to who may be in a room, sent on the room's access channel. Rooms of every kind
/// take the same changes.
#[derive(Debug)]
pub(crate) enum AccessChange {
    /// `user`'s access to the document is now `role`. `None` removes every connection of
    /// theirs with `Removed { access_revoked }`; access sends `Access` to each of their
    /// connections whose access changes.
    SetAccess { user: UserId, role: Option<Access> },
    /// The sign-in `session` ended: its connections are removed with `Removed { signed_out }`.
    EndSession { session: SessionId },
    /// The device key `key` was removed or ran out: the connections its room passes opened are
    /// removed with `Removed { signed_out }`.
    EndDeviceKey { key: Uuid },
    /// `user`'s account was disabled: their connections are removed with
    /// `Removed { account_disabled }`.
    RemoveUser { user: UserId },
    /// The document was renamed: revisions written from now on are stored under `name`.
    Renamed { name: String },
    /// The document was deleted: every connection is removed with `Removed { deleted }`.
    Deleted,
    /// Every connection is removed with `Removed { reason }`: the document's site was archived
    /// (`archived`) or deleted (`deleted`).
    Ended { reason: RemovedReason },
    /// Asks who is connected: the room answers on `reply` with every account connected (or
    /// being let in), each once. A room still loading its document answers with nobody.
    ConnectedUsers { reply: oneshot::Sender<Vec<UserId>> },
}

impl AccessChange {
    /// The change that removes the connections made with `sign_in`.
    pub(crate) fn end(sign_in: SignIn) -> Self {
        match sign_in {
            SignIn::Session(session) => Self::EndSession { session },
            SignIn::DeviceKey(key) => Self::EndDeviceKey { key },
        }
    }
}

/// The state a room starts from.
#[derive(Clone, Debug, Default)]
pub(crate) struct Initial {
    /// The document's text.
    pub doc: TextDoc,
    /// The stored revision the text came from, if any.
    pub revision: Option<RevisionId>,
    /// The document fields stored with that revision; every checkpoint keeps them.
    pub fields: Map<String, Value>,
}

/// The state of one open document. Handling a command never blocks: frames are queued with
/// `try_send` and a connection whose queue is full or closed is dropped.
pub(crate) struct Room {
    doc: DocId,
    /// The document's name, as of the room opening or the last rename it was told of;
    /// checkpoints are stored under it.
    name: String,
    /// This lifetime of the room; log positions only mean something within it.
    epoch: RoomEpoch,
    log: ServerLog<TextDoc>,
    schedule: Schedule,
    /// Who is connected, in joining order. A client id stays with the account that first used
    /// it, so nobody else can take over a connection's place, its resume position or its
    /// record of committed changes.
    members: Members<TextFrames>,
    /// Each client's last committed change, so a resend is recognised however much of the log
    /// is kept.
    last_committed: HashMap<ClientId, OpId>,
    /// Where the room reports how saving went (its members report who joined, left and was
    /// removed).
    events: EventSink,
    /// The people credited in the running checkpoint.
    saving_authors: Vec<String>,
    /// A failed checkpoint was reported and none has succeeded since.
    failure_reported: bool,
}

impl Room {
    /// A room for the document `doc` named `name`, holding `initial`, with its log at
    /// `Seq(0)` and a fresh random epoch.
    pub(crate) fn new(doc: DocId, name: String, initial: Initial, timing: Timing) -> Self {
        Self {
            doc,
            name,
            epoch: RoomEpoch(Uuid::new_v4()),
            log: ServerLog::new(initial.doc, Seq(0)),
            schedule: Schedule::new(initial.revision, Seq(0), timing).with_fields(initial.fields),
            members: Members::new(doc, EventSink::discard()),
            last_committed: HashMap::new(),
            events: EventSink::discard(),
            saving_authors: Vec::new(),
            failure_reported: false,
        }
    }

    /// The room reports its events to `events`.
    pub(crate) fn with_events(mut self, events: EventSink) -> Self {
        self.members = Members::new(self.doc, events.clone());
        self.events = events;
        self
    }

    /// An event of this room's document about saving, with no person involved.
    fn emit_save(&self, kind: &'static str, detail: serde_json::Value) {
        self.events.emit(NewEvent {
            kind,
            actor: None,
            subject: None,
            document: Some(self.doc),
            node: Some(self.doc.into()),
            detail,
        });
    }

    /// When the next checkpoint should start, if one is needed and none is running.
    fn checkpoint_due(&self) -> Option<Instant> {
        self.schedule.due(self.log.head(), self.members.is_empty())
    }

    /// Starts a checkpoint of the current document and tells everyone.
    fn start_checkpoint(&mut self) -> Option<SaveJob> {
        let head = self.log.head();
        let job = self
            .schedule
            .start(head, self.log.doc().as_str().to_owned())?;
        self.saving_authors = job.author_ids();
        self.broadcast_save(SaveState::Saving, None, head);
        Some(job)
    }

    /// Records how the running checkpoint ended and tells everyone.
    fn finish_checkpoint(&mut self, result: Result<Outcome, WriteError>) {
        let head = self.log.head();
        let wrote_commit = matches!(result, Ok(Outcome::Written(_)));
        let finished = self.schedule.finish(result, head, self.members.is_empty());
        match finished {
            Some(Finished::Saved { revision, through }) => {
                self.log
                    .truncate_through(Seq(through.0.saturating_sub(KEPT_ENTRIES)));
                self.failure_reported = false;
                let authors = std::mem::take(&mut self.saving_authors);
                if wrote_commit {
                    self.emit_save(
                        "revision.saved",
                        serde_json::json!({ "revision": revision.to_string(), "authors": authors }),
                    );
                }
                self.broadcast_save(SaveState::Saved, Some(revision.to_string()), through);
            }
            Some(Finished::Failed {
                through,
                error,
                gave_up,
            }) => {
                eprintln!(
                    "sharecraft-server: checkpoint of document {} failed: {error}",
                    self.doc.0
                );
                if gave_up {
                    eprintln!(
                        "sharecraft-server: giving up on document {}; changes after its last \
                         saved revision are lost",
                        self.doc.0
                    );
                }
                if !self.failure_reported {
                    self.failure_reported = true;
                    self.emit_save(
                        "revision.save_failed",
                        serde_json::json!({ "error": error_text(&error) }),
                    );
                }
                self.broadcast_save(SaveState::Failed, None, through);
            }
            Some(Finished::Conflict { through, current }) => {
                self.emit_save(
                    "revision.conflict",
                    serde_json::json!({ "current": current.map(|r| r.to_string()) }),
                );
                eprintln!(
                    "sharecraft-server: document {} was saved from elsewhere; its room stops \
                     saving, and changes after its last saved revision are lost",
                    self.doc.0
                );
                self.broadcast_save(SaveState::Conflict, None, through);
            }
            None => {}
        }
    }

    /// Whether nobody is connected.
    fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// Whether a checkpoint was refused because the document was saved from elsewhere. Such a
    /// room saves nothing more, refuses every change and ends as soon as it is empty.
    fn in_conflict(&self) -> bool {
        self.schedule.in_conflict()
    }

    /// Whether the room can end: nobody is connected and everything is saved (or saving was
    /// given up).
    fn may_end(&self) -> bool {
        self.members.is_empty() && self.schedule.may_end(self.log.head())
    }

    /// Carries out one command.
    pub(crate) fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Join {
                conn,
                client,
                user,
                session,
                name,
                role,
                resume,
                tx,
                accepted,
            } => {
                let can_edit = role.can_edit();
                let member = Member {
                    conn,
                    client,
                    user,
                    sign_in: SignIn::Session(session),
                    name: credited_name(&name),
                    role,
                    cursor: None,
                    tx,
                };
                let reply = match self.members.admit(member) {
                    Admission::Joined { .. } => {
                        self.join(client, can_edit, resume);
                        JoinReply::Accepted
                    }
                    Admission::Refused => JoinReply::Refused,
                };
                // The connection may have gone away meanwhile; nothing to do then.
                let _ = accepted.send(reply);
            }
            Command::Submit {
                conn,
                client,
                op_id,
                base,
                op,
            } => self.submit(conn, client, op_id, base, op),
            Command::Cursor { conn, client, at } => self.cursor(conn, client, at),
            Command::Leave { conn, client } => self.leave(conn, client),
        }
    }

    /// Carries out one access change.
    pub(crate) fn apply_access(&mut self, change: AccessChange) {
        members::apply_access(self, change);
    }

    /// Sends `client`, just admitted, the document (or what it missed) and everyone the new
    /// people list.
    fn join(&mut self, client: ClientId, can_edit: bool, resume: Option<Resume>) {
        self.schedule.joined();
        let epoch = self.epoch;
        let seq = self.log.head();
        let text = self.log.doc().as_str().to_owned();
        let revision = self.schedule.revision().map(ToString::to_string);
        let saved_through = self.schedule.saved_through();
        let mut msgs = Vec::new();
        // A position from another lifetime of this room means nothing here.
        let missed = resume
            .filter(|r| r.epoch == epoch)
            .and_then(|r| self.log.since(r.seq));
        match (resume, missed) {
            (None, _) => msgs.push(ServerMsg::Joined {
                epoch,
                seq,
                snapshot: Some(text),
                revision,
                participants: self.participants(),
                can_edit,
                saved_through,
            }),
            (Some(_), Some(missed)) => {
                msgs.push(ServerMsg::Joined {
                    epoch,
                    seq,
                    snapshot: None,
                    revision,
                    participants: self.participants(),
                    can_edit,
                    saved_through,
                });
                msgs.extend(missed.iter().map(|entry| ServerMsg::Committed {
                    entry: entry.clone(),
                }));
            }
            (Some(_), None) => msgs.push(ServerMsg::Reset {
                epoch,
                seq,
                snapshot: text,
                revision,
                can_edit,
                saved_through,
            }),
        }
        if self.in_conflict() {
            msgs.push(ServerMsg::Save {
                state: SaveState::Conflict,
                revision: None,
                through: saved_through,
            });
        }
        let frames = msgs.iter().filter_map(encode).collect();
        self.send(Some(client), &Outbound::Many(frames));
        self.broadcast_people();
    }

    fn submit(&mut self, conn: ConnId, client: ClientId, op_id: OpId, base: Seq, op: TextOp) {
        let Some(member) = self
            .members
            .iter()
            .find(|m| m.conn == conn && m.client == client)
        else {
            return;
        };
        // A resend of a committed change is dropped silently: this connection has already
        // received the entry through its snapshot, its catch-up or the broadcast.
        if self.last_committed.get(&client) == Some(&op_id) {
            return;
        }
        if self.in_conflict() {
            self.refuse(client, op_id, CONFLICT.to_owned());
            return;
        }
        if !member.role.can_edit() {
            self.refuse(client, op_id, READ_ONLY.to_owned());
            return;
        }
        // Credited by account, so one person in two tabs is one author.
        let author = Author {
            id: member.user.0.to_string(),
            name: member.name.clone(),
        };
        match self.log.submit(client, op_id, base, op) {
            Ok(Submitted::Committed(entry)) => {
                self.last_committed.insert(client, op_id);
                self.schedule.changed(author, entry.seq);
                if let Some(frame) = encode(&ServerMsg::Committed { entry }) {
                    self.send(None, &Outbound::One(frame));
                }
            }
            Ok(Submitted::Duplicate(_)) => {}
            Err(err) => self.refuse(client, op_id, err.to_string()),
        }
    }

    /// Tells `client` its change `op_id` was refused.
    fn refuse(&mut self, client: ClientId, op_id: OpId, reason: String) {
        if let Some(frame) = encode(&ServerMsg::Refused { op_id, reason }) {
            self.send(Some(client), &Outbound::One(frame));
        }
    }

    fn cursor(&mut self, conn: ConnId, client: ClientId, at: Option<usize>) {
        if at.is_some_and(|at| at > MAX_CURSOR) {
            return;
        }
        let Some(member) = self
            .members
            .iter_mut()
            .find(|m| m.conn == conn && m.client == client)
        else {
            return;
        };
        if member.cursor == at {
            return;
        }
        member.cursor = at;
        self.broadcast_people();
    }

    fn leave(&mut self, conn: ConnId, client: ClientId) {
        if self.members.leave(conn, client).is_some() {
            self.broadcast_people();
        }
    }

    fn participants(&self) -> Vec<Participant> {
        self.members.participants()
    }

    /// Sends everyone the people list.
    fn broadcast_people(&mut self) {
        if self.members.broadcast_people().any() {
            self.members_left();
        }
    }

    fn broadcast_save(&mut self, state: SaveState, revision: Option<String>, through: Seq) {
        let save = ServerMsg::<TextOp>::Save {
            state,
            revision,
            through,
        };
        if let Some(frame) = encode(&save) {
            self.send(None, &Outbound::One(frame));
        }
    }

    /// Queues `out` for `to`, or for everyone when `to` is `None`. A member whose queue is full
    /// or closed is removed (it reconnects and catches up), and the others are told.
    fn send(&mut self, to: Option<ClientId>, out: &Outbound) {
        if self.members.send(to, out).any() {
            self.members_left();
        }
    }

    /// After members left: the others are told who is here. Each round removes at least one
    /// member, so this ends.
    fn members_left(&mut self) {
        self.broadcast_people();
    }
}

impl AccessRules for Room {
    /// Each connection whose role changes is told with `Access`; everyone gets a new people
    /// list if any role changed.
    fn change_role(&mut self, user: UserId, role: Access) {
        let change = self.members.change_role(user, role);
        if change.departed.any() {
            self.members_left();
        }
        if change.changed {
            self.broadcast_people();
        }
    }

    fn remove(&mut self, which: &dyn Fn(&Member) -> bool, reason: RemovedReason) {
        if self.members.remove(which, reason).any() {
            self.members_left();
        }
    }

    fn rename(&mut self, name: String) {
        self.name = name;
    }

    fn connected_users(&self) -> Vec<UserId> {
        members::users_of(self.members.iter())
    }
}

/// The text room's frames, for its members.
struct TextFrames;

impl Frames for TextFrames {
    fn people(participants: Vec<Participant>) -> Option<Utf8Bytes> {
        encode(&ServerMsg::People { participants })
    }

    fn access(can_edit: bool) -> Option<Utf8Bytes> {
        encode(&ServerMsg::Access { can_edit })
    }

    fn removed(reason: RemovedReason) -> Option<Utf8Bytes> {
        encode(&ServerMsg::Removed { reason })
    }
}

fn encode(msg: &ServerMsg<TextOp>) -> Option<Utf8Bytes> {
    serde_json::to_string(msg).ok().map(Utf8Bytes::from)
}

/// `name` without control characters, `<` or `>`, and trimmed; "Guest" if what is left is not
/// a name the revision store accepts as an author name.
pub(crate) fn credited_name(name: &str) -> String {
    let kept: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>'))
        .collect();
    let trimmed = kept.trim();
    if revisions::is_valid_author_name(trimmed) {
        trimmed.to_owned()
    } else {
        DEFAULT_NAME.to_owned()
    }
}

/// The ways into one text room.
#[derive(Clone, Debug)]
pub(crate) struct RoomLink {
    /// Commands from connections, handled in arrival order. Bounded: senders wait when the room
    /// falls behind.
    pub commands: mpsc::Sender<Command>,
    /// Access changes, handled before anything else waiting, in the order sent. Unbounded, so
    /// that sending one never waits and is never refused while the room is open: an access
    /// change that could be delayed, dropped or overtaken would leave someone with rights they
    /// no longer have. They are rare: each follows a database change or a join.
    pub access: mpsc::UnboundedSender<AccessChange>,
}

impl RoomLink {
    /// A link whose room has ended: every send to it fails.
    fn closed() -> Self {
        let (commands, _) = mpsc::channel(1);
        let (access, _) = mpsc::unbounded_channel();
        Self { commands, access }
    }
}

/// The ways into an open room of either kind.
#[derive(Clone, Debug)]
pub(crate) enum Link {
    /// A text document's room.
    Text(RoomLink),
    /// A file document's session.
    File(FileLink),
    /// A live document's opaque-entry room.
    Live(LiveLink),
}

impl Link {
    /// The room's access channel.
    pub(crate) fn access(&self) -> &mpsc::UnboundedSender<AccessChange> {
        match self {
            Link::Text(link) => &link.access,
            Link::File(link) => &link.access,
            Link::Live(link) => &link.access,
        }
    }

    /// Whether the room has stopped taking commands.
    fn is_closed(&self) -> bool {
        match self {
            Link::Text(link) => link.commands.is_closed(),
            Link::File(link) => link.commands.is_closed(),
            Link::Live(link) => link.commands.is_closed(),
        }
    }
}

struct RoomHandle {
    link: Link,
    generation: u64,
}

/// The open rooms, by document: one room per document, a text room or a file session.
#[derive(Default)]
pub(crate) struct Rooms {
    open: Mutex<HashMap<DocId, RoomHandle>>,
    next_generation: AtomicU64,
    /// One lock per document with an access change under way; see [`Rooms::order_access`].
    access_order: Mutex<HashMap<DocId, Arc<tokio::sync::Mutex<()>>>>,
}

impl Rooms {
    /// The command channel of `doc`'s room, starting the room if it is not open. A new room
    /// stores its checkpoints under `name`, the document's name, and loads its document from
    /// `store` before handling commands; commands wait in its channel meanwhile. Each revision
    /// it writes is recorded in `storage.db`, if given, and the room reports what happens in it
    /// to `storage.events`. Once empty, the room stays open for `grace`.
    ///
    /// The channel can be closed by the time it is used, if the room ended meanwhile; the
    /// caller then asks again. It is closed from the start if a file session is open for
    /// `doc`, which then is no text document.
    pub(crate) fn open(
        self: &Arc<Self>,
        doc: DocId,
        name: String,
        storage: Storage,
        timing: Timing,
        grace: Duration,
    ) -> RoomLink {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = open.get(&doc)
            && !handle.link.is_closed()
        {
            return match &handle.link {
                Link::Text(link) => link.clone(),
                Link::File(_) => RoomLink::closed(),
                Link::Live(_) => RoomLink::closed(),
            };
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let (commands, rx) = mpsc::channel(COMMAND_CAPACITY);
        let (access, access_rx) = mpsc::unbounded_channel();
        let place = Place {
            rooms: Arc::clone(self),
            doc,
            generation,
        };
        let channels = Channels { rx, access_rx };
        tokio::spawn(run(place, name, channels, storage, timing, grace));
        let link = RoomLink { commands, access };
        open.insert(
            doc,
            RoomHandle {
                link: Link::Text(link.clone()),
                generation,
            },
        );
        link
    }

    /// The command channel of `doc`'s file session, starting it if it is not open; see
    /// [`crate::file_room`]. Like [`Rooms::open`], the channel can be closed by the time it is
    /// used, and is closed from the start if a text room is open for `doc`.
    pub(crate) fn open_file(
        self: &Arc<Self>,
        doc: DocId,
        name: String,
        storage: Storage,
        grace: Duration,
    ) -> FileLink {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = open.get(&doc)
            && !handle.link.is_closed()
        {
            return match &handle.link {
                Link::File(link) => link.clone(),
                Link::Text(_) => FileLink::closed(),
                Link::Live(_) => FileLink::closed(),
            };
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let place = Place {
            rooms: Arc::clone(self),
            doc,
            generation,
        };
        let link = file_room::start(place, name, storage, grace);
        open.insert(
            doc,
            RoomHandle {
                link: Link::File(link.clone()),
                generation,
            },
        );
        link
    }

    /// The command channel of `doc`'s live room, starting it if it is not open. A text room
    /// or file session already open for the same document makes the returned link closed.
    pub(crate) fn open_live(
        self: &Arc<Self>,
        doc: DocId,
        db: crate::live_store::LiveDb,
        events: EventSink,
        timing: LiveTiming,
    ) -> LiveLink {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = open.get(&doc)
            && !handle.link.is_closed()
        {
            return match &handle.link {
                Link::Live(link) => link.clone(),
                Link::Text(_) | Link::File(_) => LiveLink::closed(),
            };
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let place = Place {
            rooms: Arc::clone(self),
            doc,
            generation,
        };
        let link = live_room::start_live(place, db, events, timing);
        open.insert(
            doc,
            RoomHandle {
                link: Link::Live(link.clone()),
                generation,
            },
        );
        link
    }

    /// The live room of `doc` if one is open; never opens one.
    pub(crate) fn live_link(&self, doc: DocId) -> Option<LiveLink> {
        match self.link(doc) {
            Some(Link::Live(link)) if !link.commands.is_closed() => Some(link),
            _ => None,
        }
    }

    /// Sends the access change `change` to `doc`'s room. Nothing happens if the room is not
    /// open: whoever joins next is checked afresh. Never waits.
    pub(crate) fn send_to(&self, doc: DocId, change: AccessChange) {
        if let Some(link) = self.link(doc) {
            // An error means the room has just ended, with nobody left in it.
            let _ = link.access().send(change);
        }
    }

    /// Sends an access change made by `make` to every open room. Never waits.
    pub(crate) fn send_all(&self, make: impl Fn() -> AccessChange) {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        for handle in open.values() {
            let _ = handle.link.access().send(make());
        }
    }

    /// The documents with a room open, in no particular order.
    pub(crate) fn open_documents(&self) -> Vec<DocId> {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.iter()
            .filter(|(_, handle)| !handle.link.is_closed())
            .map(|(doc, _)| *doc)
            .collect()
    }

    /// Everyone connected to `doc`'s room (or being let in), each once, asked of the room over
    /// its access channel, so the answer comes after every access change sent before. Nobody if
    /// no room is open or it ends before answering; a room still loading its document answers
    /// with nobody, as joins wait until it has loaded.
    pub(crate) fn connected_users(
        &self,
        doc: DocId,
    ) -> impl Future<Output = Vec<UserId>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let asked = self.link(doc).is_some_and(|link| {
            link.access()
                .send(AccessChange::ConnectedUsers { reply })
                .is_ok()
        });
        async move {
            if asked {
                answer.await.unwrap_or_default()
            } else {
                Vec::new()
            }
        }
    }

    /// The ways into `doc`'s room, if it is open.
    pub(crate) fn link(&self, doc: DocId) -> Option<Link> {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.get(&doc).map(|handle| handle.link.clone())
    }

    /// Waits for, and then holds, the lock that keeps `doc`'s access changes in database order.
    /// Whoever reads a role to send it to the room as `SetAccess` holds it from the read until
    /// the command is sent, so the room never receives an older reading after a newer one.
    pub(crate) async fn order_access(&self, doc: DocId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut order = self
                .access_order
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // A lock that nobody holds or waits for is referenced only here; dropping it keeps
            // the map to the documents with a change under way.
            order.retain(|_, lock| Arc::strong_count(lock) > 1);
            Arc::clone(order.entry(doc).or_default())
        };
        lock.lock_owned().await
    }

    fn close(&self, doc: DocId, generation: u64) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.get(&doc).is_some_and(|h| h.generation == generation) {
            open.remove(&doc);
        }
    }
}

/// The receiving ends of a room's channels.
struct Channels {
    rx: mpsc::Receiver<Command>,
    access_rx: mpsc::UnboundedReceiver<AccessChange>,
}

/// Which registry entry a room task owns.
pub(crate) struct Place {
    rooms: Arc<Rooms>,
    doc: DocId,
    generation: u64,
}

impl Place {
    /// The document the room is for.
    pub(crate) fn doc(&self) -> DocId {
        self.doc
    }

    /// Removes the room's registry entry, unless a newer room has taken it.
    pub(crate) fn close(&self) {
        self.rooms.close(self.doc, self.generation);
    }
}

/// Where a room's document is stored (its versions in Git, their bytes in the content store),
/// where its revisions are recorded and its content claimed, if anywhere, and where it reports
/// what happens in it.
pub(crate) struct Storage {
    pub store: Arc<dyn Checkpointer>,
    pub blobs: Arc<Blobs>,
    pub db: Option<Db>,
    pub events: EventSink,
}

/// A checkpoint being written: its content stored and claimed, then committed on a blocking
/// task, then its claim settled.
pub(crate) type Running = JoinHandle<Result<Outcome, WriteError>>;

/// Loads the document, then handles commands and writes checkpoints until nobody has been
/// connected for `grace` and everything is saved, or at once when empty once in conflict.
async fn run(
    place: Place,
    mut name: String,
    channels: Channels,
    storage: Storage,
    timing: Timing,
    grace: Duration,
) {
    let doc = place.doc;
    let Channels {
        mut rx,
        mut access_rx,
    } = channels;
    let Storage {
        store,
        blobs,
        db,
        events,
    } = storage;
    let initial = match load_serving(
        load(&store, &blobs, db.as_ref(), doc),
        &mut access_rx,
        &mut name,
    )
    .await
    {
        Ok(initial) => initial,
        Err(err) => {
            eprintln!("sharecraft-server: cannot open document {}: {err}", doc.0);
            // Starting empty would later overwrite the stored document. Refuse everyone who
            // is waiting; a later join opens a fresh room that tries the load again.
            place.close();
            access_rx.close();
            refuse_waiting(&mut rx, |cmd| match cmd {
                Command::Join { accepted, .. } => Some(accepted),
                _ => None,
            });
            return;
        }
    };

    let mut room = Room::new(doc, name, initial, timing).with_events(events.clone());
    // Revisions are recorded off this task, in the order they are written: the blocking task
    // that writes one queues it before the room learns of it, and one checkpoint runs at a time.
    let recorder = db
        .clone()
        .map(|db| Recorder::start(doc, Arc::clone(&store), db, events));
    let mut running: Option<Running> = None;
    // The room opens for a join waiting in its channel; until that is handled it is empty.
    let mut empty_since = Some(Instant::now());
    // The registry holds an access sender until this task removes it, so this stays true.
    let mut access_open = true;
    loop {
        let due = match running {
            Some(_) => None,
            None => room.checkpoint_due(),
        };
        let now = Instant::now();
        // Only a grace period still running needs a wake-up; once it is over, the room ends
        // as soon as everything is saved, which a finishing checkpoint reports.
        let grace_ends = empty_since
            .map(|since| grace_end(since, grace))
            .filter(|end| *end > now);
        tokio::select! {
            // A waiting join is handled before the room can decide to end.
            biased;
            // Access changes go first, so nobody keeps rights while other commands wait.
            change = access_rx.recv(), if access_open => match change {
                Some(change) => room.apply_access(change),
                None => access_open = false,
            },
            cmd = rx.recv() => match cmd {
                Some(cmd) => room.handle(cmd),
                // The registry holds a sender until this task removes it, so this does not
                // happen; there is nobody left to serve if it does.
                None => break,
            },
            result = finished(&mut running) => {
                running = None;
                room.finish_checkpoint(result);
            }
            () = sleep_until(due) => {
                if let Some(job) = room.start_checkpoint() {
                    let store = Arc::clone(&store);
                    let blobs = Arc::clone(&blobs);
                    let db = db.clone();
                    let file_name = room.name.clone();
                    let recorder = recorder.clone();
                    running = Some(tokio::spawn(async move {
                        // Held until the claim is settled.
                        let held = blobs
                            .write_bytes(job.text().as_bytes().to_vec())
                            .await
                            .map_err(WriteError::Failed)?;
                        let blob = held.blob();
                        let written =
                            write_claimed(&blobs, db.as_ref(), store, doc, blob, Origin::EditorSave, move |store| {
                            let result = job.write(doc, &file_name, blob, store);
                            if let (Ok(Outcome::Written(revision)), Some(recorder)) =
                                (&result, &recorder)
                            {
                                recorder.written(job.base(), revision);
                            }
                            result
                        })
                        .await;
                        drop(held);
                        written
                    }));
                }
            }
            () = sleep_until(grace_ends) => {}
        }
        empty_since = match (room.is_empty(), empty_since) {
            (false, _) => None,
            (true, since) => since.or_else(|| Some(Instant::now())),
        };
        // A room in conflict has nothing to resume, so it does not wait out the grace period.
        let grace_over = empty_since
            .is_some_and(|since| room.in_conflict() || grace_end(since, grace) <= Instant::now());
        // A command that arrived meanwhile, a join above all, is handled before the room ends.
        if grace_over
            && running.is_none()
            && room.may_end()
            && rx.is_empty()
            && access_rx.is_empty()
        {
            break;
        }
    }
    place.close();
    // Nobody is left to remove or adjust.
    access_rx.close();
    rx.close();
    // Joins queued after the room decided to end are dropped unanswered, so those
    // connections open a fresh room, which loads what this one saved.
    while rx.try_recv().is_ok() {}
}

/// Closes `rx`, the command channel of a room that could not load its document, and refuses
/// every join waiting in it (`join_reply` finds a command's answer, if it is a join); a later
/// join opens a fresh room that tries the load again. Other commands are dropped.
pub(crate) fn refuse_waiting<C>(
    rx: &mut mpsc::Receiver<C>,
    join_reply: impl Fn(C) -> Option<oneshot::Sender<JoinReply>>,
) {
    rx.close();
    while let Ok(cmd) = rx.try_recv() {
        if let Some(accepted) = join_reply(cmd) {
            let _ = accepted.send(JoinReply::Refused);
        }
    }
}

/// Waits for `loading`, a room's load of its document, while taking the access changes sent
/// meanwhile, and returns what it loaded. Nobody is connected yet (joins wait in the command
/// channel until the document is loaded, and each is checked again once in), so a change about
/// people has nothing to act on; a question about who is connected is answered with nobody, and
/// a rename changes `name`, the name the room will store revisions under.
pub(crate) async fn load_serving<T>(
    loading: impl Future<Output = T>,
    access_rx: &mut mpsc::UnboundedReceiver<AccessChange>,
    name: &mut String,
) -> T {
    tokio::pin!(loading);
    loop {
        tokio::select! {
            biased;
            change = access_rx.recv() => match change {
                Some(AccessChange::Renamed { name: new }) => *name = new,
                Some(AccessChange::ConnectedUsers { reply }) => {
                    let _ = reply.send(Vec::new());
                }
                Some(
                    AccessChange::SetAccess { .. }
                    | AccessChange::EndSession { .. }
                    | AccessChange::EndDeviceKey { .. }
                    | AccessChange::RemoveUser { .. }
                    | AccessChange::Deleted
                    | AccessChange::Ended { .. },
                ) => {}
                // The registry holds a sender until the room ends, so this does not happen.
                None => return loading.await,
            },
            loaded = &mut loading => return loaded,
        }
    }
}

/// When the grace period of a room empty since `since` ends.
pub(crate) fn grace_end(since: Instant, grace: Duration) -> Instant {
    since.checked_add(grace).unwrap_or(since)
}

/// Reads the document's current revision, its text from the content store (or inline, for a
/// version saved before it), without blocking the async workers. Content the malware scanner
/// holds is not loaded: the room then refuses everyone, and a later join tries again.
async fn load(
    store: &Arc<dyn Checkpointer>,
    blobs: &Arc<Blobs>,
    db: Option<&Db>,
    doc: DocId,
) -> Result<Initial, String> {
    let store = Arc::clone(store);
    let loaded = tokio::task::spawn_blocking(move || store.load(doc))
        .await
        .map_err(|e| format!("load task failed: {e}"))?
        .map_err(|e| e.to_string())?;
    let Some(stored) = loaded else {
        return Ok(Initial::default());
    };
    if let (Some(db), revisions::Content::Blob(blob)) = (db, &stored.content)
        && let Some(scan) = db
            .availability(&blob.sha256)
            .await
            .map_err(|e| e.to_string())?
    {
        return Err(format!(
            "revision {} is held by the malware scanner ({scan})",
            stored.revision
        ));
    }
    let bytes = blobs.read_all(stored.content).await?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("revision {} is not valid UTF-8 text", stored.revision))?;
    Ok(Initial {
        doc: TextDoc::new(text),
        revision: Some(stored.revision),
        fields: stored.meta.fields,
    })
}

/// The result of the running checkpoint; never ready when none is running. A panic in the
/// write counts as a failed checkpoint.
pub(crate) async fn finished(running: &mut Option<Running>) -> Result<Outcome, WriteError> {
    match running {
        Some(handle) => match handle.await {
            Ok(result) => result,
            Err(e) => Err(WriteError::Failed(format!("checkpoint task failed: {e}"))),
        },
        None => std::future::pending().await,
    }
}

/// Waits until `due`; never ready when there is nothing due.
pub(crate) async fn sleep_until(due: Option<Instant>) {
    match due {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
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
    use crate::members::builtin_access;
    use revisions::CheckpointError;
    use std::time::Duration;
    use uuid::Uuid;

    fn new_room() -> Room {
        let timing = Timing {
            idle: Duration::from_millis(100),
            max: Duration::from_secs(30),
        };
        Room::new(
            DocId(Uuid::from_u128(77)),
            "Notes.txt".into(),
            Initial::default(),
            timing,
        )
    }

    #[test]
    fn names_are_made_valid_authors() {
        assert_eq!(credited_name("<Ann>\nX"), "AnnX");
        assert_eq!(credited_name(" <> \t"), "Guest");
        assert_eq!(credited_name("Bob"), "Bob");
        for unusable in [";", "'", "\"", "\\", ":", " ,; "] {
            assert_eq!(credited_name(unusable), "Guest", "{unusable:?}");
        }
        assert_eq!(credited_name(":)"), ":)");
    }

    #[test]
    fn saving_keeps_recent_entries_for_resume() {
        let mut room = new_room();
        let a = ClientId(Uuid::from_u128(1));
        let mut rx = join(&mut room, 1, a);
        for n in 0..1005u64 {
            frames(&mut rx);
            let len = room.log.doc().len_chars();
            room.handle(Command::Submit {
                conn: 1,
                client: a,
                op_id: OpId(Uuid::from_u128(1000 + u128::from(n))),
                base: room.log.head(),
                op: TextOp::replace(len, len, 0, "x").unwrap(),
            });
        }
        room.start_checkpoint().unwrap();
        room.finish_checkpoint(Ok(Outcome::Written(
            "0123456789012345678901234567890123456789".parse().unwrap(),
        )));
        assert_eq!(room.log.head(), Seq(1005));
        assert!(room.log.since(Seq(4)).is_none());
        assert_eq!(room.log.since(Seq(5)).unwrap().len(), 1000);
        let saved = frames(&mut rx);
        assert!(
            saved.iter().any(|m| matches!(
                m,
                ServerMsg::Save {
                    state: SaveState::Saved,
                    revision: Some(_),
                    through: Seq(1005)
                }
            )),
            "{saved:?}"
        );
    }

    fn join(room: &mut Room, conn: ConnId, client: ClientId) -> mpsc::Receiver<Outbound> {
        join_as(room, conn, client, builtin_access("editor"))
    }

    /// Joins `client` as an account of its own (the same one for every join with `client`).
    fn join_as(
        room: &mut Room,
        conn: ConnId,
        client: ClientId,
        role: Access,
    ) -> mpsc::Receiver<Outbound> {
        join_user(room, conn, client, UserId(client.0), role).0
    }

    /// Joins `client` as `user`; returns the connection's queue and the room's answer.
    fn join_user(
        room: &mut Room,
        conn: ConnId,
        client: ClientId,
        user: UserId,
        role: Access,
    ) -> (mpsc::Receiver<Outbound>, JoinReply) {
        let (tx, rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (accepted, mut reply) = oneshot::channel();
        room.handle(Command::Join {
            conn,
            client,
            user,
            session: SessionId(Uuid::from_u128(600 + u128::from(conn))),
            name: "A".into(),
            role,
            resume: None,
            tx,
            accepted,
        });
        (rx, reply.try_recv().unwrap())
    }

    fn frames(rx: &mut mpsc::Receiver<Outbound>) -> Vec<ServerMsg<TextOp>> {
        let mut out = Vec::new();
        while let Ok(o) = rx.try_recv() {
            let list = match o {
                Outbound::One(f) => vec![f],
                Outbound::Many(fs) => fs,
            };
            out.extend(
                list.iter()
                    .map(|f| serde_json::from_str(f.as_str()).unwrap()),
            );
        }
        out
    }

    fn submit(room: &mut Room, client: ClientId, op_id: OpId, base: Seq, text: &str) {
        room.handle(Command::Submit {
            conn: 1,
            client,
            op_id,
            base,
            op: TextOp::replace(0, 0, 0, text).unwrap(),
        });
    }

    #[test]
    fn resend_after_log_truncation_is_not_applied_twice() {
        let mut room = new_room();
        let client = ClientId(Uuid::from_u128(1));
        let op_id = OpId(Uuid::from_u128(2));
        let mut rx = join(&mut room, 1, client);
        submit(&mut room, client, op_id, Seq(0), "abc");
        assert_eq!(room.log.doc().as_str(), "abc");
        room.log.truncate_through(Seq(1));
        frames(&mut rx);

        submit(&mut room, client, op_id, Seq(0), "abc");
        assert_eq!(room.log.doc().as_str(), "abc");
        assert_eq!(room.log.head(), Seq(1));
        // The entry is gone from the log; the resend is still recognised and dropped silently.
        assert!(frames(&mut rx).is_empty());
    }

    #[test]
    fn resend_of_kept_entry_is_dropped_silently() {
        let mut room = new_room();
        let a = ClientId(Uuid::from_u128(1));
        let b = ClientId(Uuid::from_u128(3));
        let first = OpId(Uuid::from_u128(2));
        let second = OpId(Uuid::from_u128(4));
        let mut rx_a = join(&mut room, 1, a);
        let mut rx_b = join(&mut room, 2, b);
        submit(&mut room, a, first, Seq(0), "abc");
        room.handle(Command::Submit {
            conn: 1,
            client: a,
            op_id: second,
            base: Seq(1),
            op: TextOp::replace(3, 3, 0, "d").unwrap(),
        });
        frames(&mut rx_a);
        frames(&mut rx_b);

        // The last change is caught by the room's own record ...
        submit(&mut room, a, second, Seq(1), "x");
        // ... and an earlier one by the log's duplicate check.
        submit(&mut room, a, first, Seq(0), "abc");
        assert_eq!(room.log.head(), Seq(2));
        assert_eq!(room.log.doc().as_str(), "abcd");
        assert!(frames(&mut rx_a).is_empty());
        assert!(frames(&mut rx_b).is_empty());
    }

    #[test]
    fn resume_from_another_epoch_is_reset() {
        let mut room = new_room();
        let a = ClientId(Uuid::from_u128(1));
        let _rx_a = join(&mut room, 1, a);
        submit(&mut room, a, OpId(Uuid::from_u128(2)), Seq(0), "abc");

        let (tx, mut rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (accepted, _) = oneshot::channel();
        room.handle(Command::Join {
            conn: 2,
            client: ClientId(Uuid::from_u128(5)),
            user: UserId(Uuid::from_u128(6)),
            session: SessionId(Uuid::from_u128(7)),
            name: "B".into(),
            role: builtin_access("editor"),
            resume: Some(Resume {
                epoch: RoomEpoch(Uuid::from_u128(99)),
                seq: Seq(1),
            }),
            tx,
            accepted,
        });
        let got = frames(&mut rx);
        assert!(
            matches!(got.first(), Some(ServerMsg::Reset { epoch, seq: Seq(1), snapshot, .. })
                if *epoch == room.epoch && snapshot == "abc"),
            "{got:?}"
        );
    }

    #[test]
    fn full_queue_drops_that_member_only() {
        let mut room = new_room();
        let slow = ClientId(Uuid::from_u128(1));
        let fast = ClientId(Uuid::from_u128(2));
        let _slow_rx = join(&mut room, 1, slow);
        let mut fast_rx = join(&mut room, 2, fast);
        for n in 0..OUTBOUND_CAPACITY {
            frames(&mut fast_rx);
            let op_id = OpId(Uuid::from_u128(100 + n as u128));
            let base = room.log.head();
            let len = room.log.doc().len_chars();
            room.handle(Command::Submit {
                conn: 2,
                client: fast,
                op_id,
                base,
                op: TextOp::replace(len, len, 0, "x").unwrap(),
            });
        }
        assert_eq!(room.members.len(), 1);
        assert_eq!(room.members[0].client, fast);
    }

    #[test]
    fn dropped_member_is_recorded_as_having_left() {
        let (events, mut recorded) = EventSink::channel();
        let mut room = new_room().with_events(events);
        let slow = ClientId(Uuid::from_u128(1));
        let fast = ClientId(Uuid::from_u128(2));
        let _slow_rx = join(&mut room, 1, slow);
        let mut fast_rx = join(&mut room, 2, fast);
        for n in 0..OUTBOUND_CAPACITY {
            frames(&mut fast_rx);
            let op_id = OpId(Uuid::from_u128(100 + n as u128));
            let base = room.log.head();
            let len = room.log.doc().len_chars();
            room.handle(Command::Submit {
                conn: 2,
                client: fast,
                op_id,
                base,
                op: TextOp::replace(len, len, 0, "x").unwrap(),
            });
        }
        let mut kinds = Vec::new();
        while let Ok(event) = recorded.try_recv() {
            kinds.push((event.kind, event.subject));
        }
        let slow_user = Some(UserId(slow.0));
        let fast_user = Some(UserId(fast.0));
        assert_eq!(
            kinds,
            vec![
                ("editing.joined", slow_user),
                ("editing.joined", fast_user),
                ("editing.left", slow_user),
            ]
        );
    }

    #[test]
    fn stale_connection_cannot_act_after_replacement() {
        let mut room = new_room();
        let a = ClientId(Uuid::from_u128(1));
        let _old = join(&mut room, 1, a);
        let mut new = join(&mut room, 2, a);
        assert_eq!(room.members.len(), 1);
        room.handle(Command::Leave { conn: 1, client: a });
        assert_eq!(room.members.len(), 1);
        frames(&mut new);
        room.handle(Command::Submit {
            conn: 1,
            client: a,
            op_id: OpId(Uuid::from_u128(9)),
            base: Seq(0),
            op: TextOp::replace(0, 0, 0, "z").unwrap(),
        });
        assert_eq!(room.log.head(), Seq(0));
    }

    #[test]
    fn viewer_submit_is_refused_as_read_only() {
        let mut room = new_room();
        let viewer = ClientId(Uuid::from_u128(1));
        let mut rx = join_as(&mut room, 1, viewer, builtin_access("viewer"));
        let joined = frames(&mut rx);
        assert!(
            matches!(
                joined.first(),
                Some(ServerMsg::Joined {
                    can_edit: false,
                    ..
                })
            ),
            "{joined:?}"
        );
        let op_id = OpId(Uuid::from_u128(2));
        submit(&mut room, viewer, op_id, Seq(0), "x");
        assert_eq!(room.log.head(), Seq(0));
        assert!(room.checkpoint_due().is_none());
        let got = frames(&mut rx);
        assert!(
            matches!(got.as_slice(), [ServerMsg::Refused { op_id: id, reason }]
                if *id == op_id && reason == "read_only"),
            "{got:?}"
        );
    }

    #[test]
    fn stale_checkpoint_refuses_every_later_change() {
        let mut room = new_room();
        let a = ClientId(Uuid::from_u128(1));
        let mut rx = join(&mut room, 1, a);
        submit(&mut room, a, OpId(Uuid::from_u128(2)), Seq(0), "abc");
        room.start_checkpoint().unwrap();
        frames(&mut rx);
        room.finish_checkpoint(Err(WriteError::Stale { current: None }));
        let got = frames(&mut rx);
        assert!(
            matches!(
                got.as_slice(),
                [ServerMsg::Save {
                    state: SaveState::Conflict,
                    revision: None,
                    through: Seq(1)
                }]
            ),
            "{got:?}"
        );

        let op_id = OpId(Uuid::from_u128(3));
        submit(&mut room, a, op_id, Seq(1), "x");
        assert_eq!(room.log.head(), Seq(1));
        let got = frames(&mut rx);
        assert!(
            matches!(got.as_slice(), [ServerMsg::Refused { op_id: id, reason }]
                if *id == op_id && reason == "conflict"),
            "{got:?}"
        );
        assert!(room.checkpoint_due().is_none());
        assert!(room.start_checkpoint().is_none());

        // Whoever joins now is told at once; once empty, the room may end unsaved.
        let b = ClientId(Uuid::from_u128(4));
        let mut rx_b = join(&mut room, 2, b);
        assert!(frames(&mut rx_b).iter().any(|m| matches!(
            m,
            ServerMsg::Save {
                state: SaveState::Conflict,
                ..
            }
        )));
        room.handle(Command::Leave { conn: 1, client: a });
        room.handle(Command::Leave { conn: 2, client: b });
        assert!(room.may_end());
    }

    #[test]
    fn set_access_for_someone_absent_does_nothing() {
        let mut room = new_room();
        let a = ClientId(Uuid::from_u128(1));
        let mut rx = join(&mut room, 1, a);
        frames(&mut rx);
        let absent = UserId(Uuid::from_u128(99));
        for role in [
            None,
            Some(builtin_access("viewer")),
            Some(builtin_access("owner")),
        ] {
            room.apply_access(AccessChange::SetAccess { user: absent, role });
        }
        room.apply_access(AccessChange::EndSession {
            session: SessionId(Uuid::from_u128(99)),
        });
        room.apply_access(AccessChange::RemoveUser { user: absent });
        assert_eq!(room.members.len(), 1);
        assert_eq!(room.members[0].role, builtin_access("editor"));
        assert!(frames(&mut rx).is_empty());
    }

    #[test]
    fn removed_is_the_last_frame_queued() {
        let mut room = new_room();
        let a = ClientId(Uuid::from_u128(1));
        let b = ClientId(Uuid::from_u128(2));
        let mut rx_a = join(&mut room, 1, a);
        let mut rx_b = join(&mut room, 2, b);
        frames(&mut rx_a);
        room.apply_access(AccessChange::SetAccess {
            user: UserId(b.0),
            role: None,
        });
        let got = frames(&mut rx_b);
        assert!(
            matches!(
                got.last(),
                Some(ServerMsg::Removed {
                    reason: RemovedReason::AccessRevoked
                })
            ),
            "{got:?}"
        );
        // The room let go of the queue, so the connection ends after that frame.
        assert!(matches!(
            rx_b.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        let seen = frames(&mut rx_a);
        assert!(
            matches!(seen.as_slice(), [ServerMsg::People { participants }]
                if participants.len() == 1 && participants[0].client == a),
            "{seen:?}"
        );

        // A change the removed connection sends afterwards is ignored.
        room.handle(Command::Submit {
            conn: 2,
            client: b,
            op_id: OpId(Uuid::from_u128(5)),
            base: Seq(0),
            op: TextOp::replace(0, 0, 0, "late").unwrap(),
        });
        assert_eq!(room.log.head(), Seq(0));
    }

    /// Loads every document as empty; never asked to write in these tests.
    struct Blank;

    impl Checkpointer for Blank {
        fn write(&self, _c: &revisions::Checkpoint<'_>) -> Result<Outcome, CheckpointError> {
            panic!("nothing is written in this test");
        }

        fn load(&self, _doc: DocId) -> Result<Option<revisions::Stored>, CheckpointError> {
            Ok(None)
        }

        fn load_at(
            &self,
            _doc: DocId,
            _revision: &RevisionId,
        ) -> Result<Option<revisions::Stored>, CheckpointError> {
            Ok(None)
        }

        fn describe(
            &self,
            _doc: DocId,
            _revision: &RevisionId,
        ) -> Result<Option<revisions::RevisionInfo>, CheckpointError> {
            Ok(None)
        }

        fn history(&self, _doc: DocId) -> Result<Vec<revisions::RevisionInfo>, CheckpointError> {
            Ok(Vec::new())
        }

        fn documents(&self) -> Result<Vec<DocId>, revisions::GitError> {
            Ok(Vec::new())
        }
    }

    // The test runtime has one thread, so the room task runs only while the test awaits.
    #[tokio::test]
    async fn access_change_gets_through_a_full_command_queue() {
        let blob_dir = tempfile::tempdir().unwrap();
        let rooms = Arc::new(Rooms::default());
        let store: Arc<dyn Checkpointer> = Arc::new(Blank);
        let doc = DocId(Uuid::from_u128(77));
        let timing = Timing {
            idle: Duration::from_millis(100),
            max: Duration::from_secs(30),
        };
        let link = rooms.open(
            doc,
            "Notes.txt".into(),
            Storage {
                store: Arc::clone(&store),
                blobs: crate::blobs::test_blobs(blob_dir.path()),
                db: None,
                events: EventSink::discard(),
            },
            timing,
            Duration::from_secs(60),
        );
        let bob = UserId(Uuid::from_u128(2));
        let (tx, mut out) = mpsc::channel(OUTBOUND_CAPACITY);
        let (accepted, reply) = oneshot::channel();
        link.commands
            .send(Command::Join {
                conn: 1,
                client: ClientId(Uuid::from_u128(1)),
                user: bob,
                session: SessionId(Uuid::from_u128(3)),
                name: "Bob".into(),
                role: builtin_access("editor"),
                resume: None,
                tx,
                accepted,
            })
            .await
            .unwrap();
        assert_eq!(reply.await.unwrap(), JoinReply::Accepted);

        // Fill the room's command queue without letting the room run.
        let other = ClientId(Uuid::from_u128(9));
        while link
            .commands
            .try_send(Command::Cursor {
                conn: 9,
                client: other,
                at: None,
            })
            .is_ok()
        {}
        // The change is handed over without waiting for room in that queue ...
        rooms.send_to(
            doc,
            AccessChange::SetAccess {
                user: bob,
                role: None,
            },
        );
        assert_eq!(link.commands.capacity(), 0, "the room ran meanwhile");

        // ... and once the room runs, Bob is removed rather than left with his old rights.
        let mut got = Vec::new();
        while let Some(o) = tokio::time::timeout(Duration::from_secs(5), out.recv())
            .await
            .unwrap()
        {
            let list = match o {
                Outbound::One(f) => vec![f],
                Outbound::Many(fs) => fs,
            };
            got.extend(
                list.iter()
                    .map(|f| serde_json::from_str::<ServerMsg<TextOp>>(f.as_str()).unwrap()),
            );
        }
        assert!(
            matches!(
                got.last(),
                Some(ServerMsg::Removed {
                    reason: RemovedReason::AccessRevoked
                })
            ),
            "{got:?}"
        );
    }

    /// A checkpoint that waits until the test lets it finish.
    struct Gated {
        started: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Checkpointer for Gated {
        fn write(&self, _c: &revisions::Checkpoint<'_>) -> Result<Outcome, CheckpointError> {
            self.started.lock().unwrap().send(()).unwrap();
            self.gate.lock().unwrap().recv().unwrap();
            Ok(Outcome::Written(format!("{:040x}", 1).parse().unwrap()))
        }

        fn load(&self, _doc: DocId) -> Result<Option<revisions::Stored>, CheckpointError> {
            Ok(None)
        }

        fn load_at(
            &self,
            _doc: DocId,
            _revision: &RevisionId,
        ) -> Result<Option<revisions::Stored>, CheckpointError> {
            Ok(None)
        }

        fn describe(
            &self,
            _doc: DocId,
            _revision: &RevisionId,
        ) -> Result<Option<revisions::RevisionInfo>, CheckpointError> {
            Ok(None)
        }

        fn history(&self, _doc: DocId) -> Result<Vec<revisions::RevisionInfo>, CheckpointError> {
            Ok(Vec::new())
        }

        fn documents(&self) -> Result<Vec<DocId>, revisions::GitError> {
            Ok(Vec::new())
        }
    }

    /// An empty room whose grace period is over only waits for its last checkpoint. When that
    /// checkpoint finishes in the same moment a join is waiting, the join is accepted and the
    /// room stays; it does not give up and end, leaving the join unanswered. The test thread
    /// is the room's only thread, so the room sees the join and the finished checkpoint
    /// together.
    #[tokio::test]
    async fn pending_join_wins_over_giving_up() {
        let blob_dir = tempfile::tempdir().unwrap();
        let (started_tx, started) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let store: Arc<dyn Checkpointer> = Arc::new(Gated {
            started: std::sync::Mutex::new(started_tx),
            gate: std::sync::Mutex::new(gate),
        });
        let rooms = Arc::new(Rooms::default());
        let doc = DocId(Uuid::from_u128(78));
        let link = rooms.open(
            doc,
            "Notes.txt".into(),
            Storage {
                store,
                blobs: crate::blobs::test_blobs(blob_dir.path()),
                db: None,
                events: EventSink::discard(),
            },
            Timing {
                idle: Duration::from_millis(100),
                max: Duration::from_secs(30),
            },
            Duration::from_millis(20),
        );
        let join = |n: u128| {
            let (tx, out) = mpsc::channel(OUTBOUND_CAPACITY);
            let (accepted, reply) = oneshot::channel();
            let cmd = Command::Join {
                conn: u64::try_from(n).unwrap(),
                client: ClientId(Uuid::from_u128(n)),
                user: UserId(Uuid::from_u128(2)),
                session: SessionId(Uuid::from_u128(3)),
                name: "Bob".into(),
                role: builtin_access("editor"),
                resume: None,
                tx,
                accepted,
            };
            (cmd, reply, out)
        };

        // Bob types and leaves: the empty room has an unsaved change and starts saving at once.
        let (first, first_reply, _first_out) = join(1);
        link.commands.send(first).await.unwrap();
        assert_eq!(first_reply.await.unwrap(), JoinReply::Accepted);
        let bob = ClientId(Uuid::from_u128(1));
        link.commands
            .send(Command::Submit {
                conn: 1,
                client: bob,
                op_id: OpId(Uuid::from_u128(5)),
                base: Seq(0),
                op: TextOp::replace(0, 0, 0, "x").unwrap(),
            })
            .await
            .unwrap();
        link.commands
            .send(Command::Leave {
                conn: 1,
                client: bob,
            })
            .await
            .unwrap();
        tokio::task::spawn_blocking(move || {
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            started
        })
        .await
        .unwrap();

        // The grace period ends while the checkpoint is still being written. With the room not
        // running, a join queues up and the checkpoint is let go; both wait for the room.
        std::thread::sleep(Duration::from_millis(100));
        let (second, second_reply, _second_out) = join(4);
        link.commands.send(second).await.unwrap();
        release.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(200));

        let reply = tokio::time::timeout(Duration::from_secs(5), second_reply)
            .await
            .expect("the join was not answered in time")
            .expect("the room ended and dropped the join unanswered");
        assert_eq!(reply, JoinReply::Accepted);
        assert!(rooms.link(doc).is_some(), "the room ended despite the join");
    }

    /// Loads only once the test lets it; records the file name of each checkpoint written.
    struct HeldLoad {
        gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        written: std::sync::Mutex<Vec<String>>,
    }

    impl Checkpointer for HeldLoad {
        fn write(&self, c: &revisions::Checkpoint<'_>) -> Result<Outcome, CheckpointError> {
            self.written.lock().unwrap().push(c.file_name.to_owned());
            Ok(Outcome::Written(format!("{:040x}", 1).parse().unwrap()))
        }

        fn load(&self, _doc: DocId) -> Result<Option<revisions::Stored>, CheckpointError> {
            self.gate.lock().unwrap().recv().unwrap();
            Ok(None)
        }

        fn load_at(
            &self,
            _doc: DocId,
            _revision: &RevisionId,
        ) -> Result<Option<revisions::Stored>, CheckpointError> {
            Ok(None)
        }

        fn describe(
            &self,
            _doc: DocId,
            _revision: &RevisionId,
        ) -> Result<Option<revisions::RevisionInfo>, CheckpointError> {
            Ok(None)
        }

        fn history(&self, _doc: DocId) -> Result<Vec<revisions::RevisionInfo>, CheckpointError> {
            Ok(Vec::new())
        }

        fn documents(&self) -> Result<Vec<DocId>, revisions::GitError> {
            Ok(Vec::new())
        }
    }

    /// A room still loading its document answers who is connected (nobody) and takes a rename;
    /// once loaded it names who joined, and stores its checkpoint under the new name.
    #[tokio::test]
    async fn loading_room_answers_and_takes_a_rename() {
        let blob_dir = tempfile::tempdir().unwrap();
        let (release, gate) = std::sync::mpsc::channel();
        let store = Arc::new(HeldLoad {
            gate: std::sync::Mutex::new(gate),
            written: std::sync::Mutex::default(),
        });
        let rooms = Arc::new(Rooms::default());
        let doc = DocId(Uuid::from_u128(79));
        let link = rooms.open(
            doc,
            "Plan.txt".into(),
            Storage {
                store: Arc::clone(&store) as Arc<dyn Checkpointer>,
                blobs: crate::blobs::test_blobs(blob_dir.path()),
                db: None,
                events: EventSink::discard(),
            },
            Timing {
                idle: Duration::from_millis(10),
                max: Duration::from_secs(30),
            },
            Duration::from_secs(60),
        );
        assert_eq!(rooms.open_documents(), vec![doc]);
        let asked = tokio::time::timeout(Duration::from_secs(5), rooms.connected_users(doc));
        assert_eq!(asked.await.expect("a loading room did not answer"), vec![]);
        rooms.send_to(
            doc,
            AccessChange::Renamed {
                name: "Notes.txt".into(),
            },
        );

        let bob = UserId(Uuid::from_u128(2));
        let (tx, _out) = mpsc::channel(OUTBOUND_CAPACITY);
        let (accepted, reply) = oneshot::channel();
        link.commands
            .send(Command::Join {
                conn: 1,
                client: ClientId(Uuid::from_u128(1)),
                user: bob,
                session: SessionId(Uuid::from_u128(3)),
                name: "Bob".into(),
                role: builtin_access("editor"),
                resume: None,
                tx,
                accepted,
            })
            .await
            .unwrap();
        release.send(()).unwrap();
        assert_eq!(reply.await.unwrap(), JoinReply::Accepted);
        assert_eq!(rooms.connected_users(doc).await, vec![bob]);
        assert_eq!(
            rooms.connected_users(DocId(Uuid::from_u128(80))).await,
            vec![]
        );

        link.commands
            .send(Command::Submit {
                conn: 1,
                client: ClientId(Uuid::from_u128(1)),
                op_id: OpId(Uuid::from_u128(5)),
                base: Seq(0),
                op: TextOp::replace(0, 0, 0, "x").unwrap(),
            })
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.written.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "nothing was saved");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*store.written.lock().unwrap(), vec!["Notes.txt".to_owned()]);
    }

    #[test]
    fn access_locks_are_dropped_once_unused() {
        let rooms = Rooms::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            for n in 0..10u128 {
                drop(rooms.order_access(DocId(Uuid::from_u128(n))).await);
            }
            let held = rooms.order_access(DocId(Uuid::from_u128(99))).await;
            assert_eq!(rooms.access_order.lock().unwrap().len(), 1);
            drop(held);
        });
    }

    #[test]
    fn every_role_change_is_told() {
        let mut room = new_room();
        let a = ClientId(Uuid::from_u128(1));
        let mut rx = join(&mut room, 1, a);
        frames(&mut rx);
        let user = UserId(a.0);

        // Editor to owner: they may still edit, and are told, so the page can offer sharing.
        room.apply_access(AccessChange::SetAccess {
            user,
            role: Some(builtin_access("owner")),
        });
        let got = frames(&mut rx);
        assert!(
            matches!(
                got.as_slice(),
                [
                    ServerMsg::Access { can_edit: true },
                    ServerMsg::People { .. }
                ]
            ),
            "{got:?}"
        );

        // Owner to editor: told again, so the page can take sharing away.
        room.apply_access(AccessChange::SetAccess {
            user,
            role: Some(builtin_access("editor")),
        });
        let got = frames(&mut rx);
        assert!(
            matches!(
                got.as_slice(),
                [
                    ServerMsg::Access { can_edit: true },
                    ServerMsg::People { .. }
                ]
            ),
            "{got:?}"
        );

        room.apply_access(AccessChange::SetAccess {
            user,
            role: Some(builtin_access("viewer")),
        });
        let got = frames(&mut rx);
        assert!(
            matches!(got.as_slice(), [ServerMsg::Access { can_edit: false }, ServerMsg::People { participants }]
                if !participants[0].can_edit),
            "{got:?}"
        );

        // The same role again changes nothing.
        room.apply_access(AccessChange::SetAccess {
            user,
            role: Some(builtin_access("viewer")),
        });
        assert!(frames(&mut rx).is_empty());
    }

    #[test]
    fn client_id_stays_with_the_account_that_first_used_it() {
        let mut room = new_room();
        let ann = UserId(Uuid::from_u128(10));
        let bob = UserId(Uuid::from_u128(11));
        let client = ClientId(Uuid::from_u128(1));
        let (mut ann_rx, reply) = join_user(&mut room, 1, client, ann, builtin_access("editor"));
        assert_eq!(reply, JoinReply::Accepted);
        frames(&mut ann_rx);

        // While Ann is here, Bob cannot take her place.
        let (mut bob_rx, reply) = join_user(&mut room, 2, client, bob, builtin_access("owner"));
        assert_eq!(reply, JoinReply::Refused);
        assert!(frames(&mut bob_rx).is_empty());
        assert_eq!(room.members.len(), 1);
        assert_eq!(room.members[0].conn, 1);
        assert!(
            frames(&mut ann_rx).is_empty(),
            "nobody is told of a refused join"
        );

        // Nor after she has left.
        room.handle(Command::Leave { conn: 1, client });
        assert!(room.members.is_empty());
        let (mut bob_rx, reply) = join_user(&mut room, 3, client, bob, builtin_access("owner"));
        assert_eq!(reply, JoinReply::Refused);
        assert!(frames(&mut bob_rx).is_empty());
        assert!(room.members.is_empty());

        // Ann herself comes back with it.
        let (mut ann_rx, reply) = join_user(&mut room, 4, client, ann, builtin_access("editor"));
        assert_eq!(reply, JoinReply::Accepted);
        assert!(matches!(
            frames(&mut ann_rx).first(),
            Some(ServerMsg::Joined { .. })
        ));
        assert_eq!(room.members.len(), 1);
        assert_eq!(room.members[0].user, ann);
    }
}
