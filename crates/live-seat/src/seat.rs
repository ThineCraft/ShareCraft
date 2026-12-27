//! The live seat: the live client and the editor while a session runs, beside the app.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use collab_core::ids::Seq;
use collab_live::client::{
    AgreedSnapshot, ClientError, Crash, EntryView, Event, LiveClient, LiveConfig, LiveEditor,
    LocalError, Mode, Outcome, Phase, Stamp, Step,
};
use collab_live::ids::{IdError, LiveId};
use protocol::live::{AGREEMENT_EVERY, LiveBuild, LiveClientMsg, MajorReason, RefusedReason};
use serde_json::{Value as Json, json};

use crate::messages::{LiveEditorMsg, LivePageMsg, MAX_PEOPLE, PageBase, PagePerson};

/// The shortest time between two presence notes sent, in milliseconds; a change held back by
/// it goes on a later tick.
pub const MIN_PRESENCE_INTERVAL_MS: u64 = 100;

/// The crash note's key in the frame's session storage: `<prefix>-live-applying:<document>`.
pub fn crash_note_key(prefix: &str, document: &str) -> String {
    format!("{prefix}-live-applying:{document}")
}

/// Where the crash note is kept: the frame's session storage on the web. A failure to store is
/// logged without content and does not stop the session.
pub trait CrashNotes: Send + Sync {
    fn read(&self, key: &str) -> Option<String>;
    fn write(&self, key: &str, value: &str);
    fn remove(&self, key: &str);
}

/// What a live editor starts from.
pub enum BaseKind<'a> {
    /// The empty document, for a log with no stored revision.
    Empty,
    /// The document's stored file, with fresh identities alike on every machine.
    File { bytes: &'a [u8] },
    /// A durable checkpoint with its identity data, loaded under its stamp. With `compact`, the
    /// identities it recorded as deleted are forgotten as it loads.
    Checkpoint {
        bytes: &'a [u8],
        session_data: &'a [u8],
        stamp: Stamp,
        compact: bool,
    },
}

/// The exact agreed state at a log position, for a checkpoint or a fingerprint.
pub enum Agreed<'a, E: LiveEditor> {
    /// What is shown is exactly the agreed state.
    Editor(&'a E),
    /// Waiting work is shown: the saved copy of the agreed state.
    Saved(&'a E::Snapshot),
}

/// A checkpoint written from the agreed state.
#[derive(Clone)]
pub struct Checkpoint {
    /// The file's bytes, the same on every machine for the same agreed state.
    pub bytes: Vec<u8>,
    /// The identity data a base needs, uploaded with the bytes.
    pub session_data: Vec<u8>,
    /// The SHA-256 of `bytes`.
    pub sha256: [u8; 32],
    /// The SHA-256 of `session_data`.
    pub session_sha256: [u8; 32],
    /// The digest of the entered content, which editors compare every
    /// [`AGREEMENT_EVERY`] entries.
    pub entered: [u8; 32],
}

/// Makes lasting ids under this client's participant number: `ids(count)` gives the first of
/// `count` new ids in a row.
pub type IdMaker<'a> = dyn FnMut(u32) -> Result<LiveId, IdError> + 'a;

/// What one editor gives the seat: its format, its document and its bases.
pub trait SeatAdapter {
    /// The editor the live client applies changes to.
    type Editor: LiveEditor;
    /// What the screen shows, lent from the editor for each frame.
    type Session;

    /// The editor's prefix in message types (`pdfcraft`).
    fn prefix(&self) -> &'static str;
    /// The editor's live format (`pdfcraft/1`).
    fn format(&self) -> &'static str;
    /// The editor's engine, named on every join; `None` when the room need not match one.
    fn engine(&self) -> Option<String> {
        None
    }
    /// The kind of build: a browser or a desktop editor.
    fn build(&self) -> LiveBuild {
        LiveBuild::Browser
    }
    /// A new editor at `base`. Work is done in a new editor, so a base that cannot be opened
    /// leaves the current one as it was.
    fn load_base(&mut self, base: BaseKind<'_>) -> Result<Self::Editor, String>;
    /// A checkpoint of the agreed `state` at log position `at`.
    fn checkpoint(&self, state: Agreed<'_, Self::Editor>, at: Seq) -> Result<Checkpoint, String>;
    /// The entered digest of the agreed `state` at `at`, reported every [`AGREEMENT_EVERY`]
    /// entries.
    fn entered(&self, state: Agreed<'_, Self::Editor>, at: Seq) -> Option<[u8; 32]> {
        self.checkpoint(state, at)
            .ok()
            .map(|checkpoint| checkpoint.entered)
    }
    /// The room gave this client its participant number `participant` (again after every step,
    /// and a new one after a return): the editor makes its new identities under it.
    fn placed(&mut self, editor: &mut Self::Editor, participant: u32) {
        let _ = (editor, participant);
    }
    /// Where the person is now, as an opaque note for the others; `None` sends nothing.
    fn presence(&self, editor: &Self::Editor) -> Option<String> {
        let _ = editor;
        None
    }
    /// Called with every step the live client made, before the seat handles its events: the
    /// editor settles its own Undo history here and adds the notices only it can word.
    fn after(&mut self, editor: &mut Self::Editor, step: &Step, notices: &mut Vec<Json>) {
        let _ = (editor, step, notices);
    }
    /// The session inside an editor, for the screen.
    fn session_mut(editor: &mut Self::Editor) -> &mut Self::Session;
    /// The session an editor holds, unshared, once the live session stops.
    fn into_session(editor: Self::Editor) -> Self::Session;
}

/// The editor with the crash note, which the client keeps through
/// [`LiveEditor::note_applying`].
struct Noted<E> {
    editor: E,
    note: Box<dyn FnMut(Option<Seq>)>,
}

impl<E: LiveEditor> LiveEditor for Noted<E> {
    type Snapshot = E::Snapshot;

    fn snapshot(&self) -> E::Snapshot {
        self.editor.snapshot()
    }

    fn restore(&mut self, snapshot: &E::Snapshot) {
        self.editor.restore(snapshot);
    }

    fn apply(&mut self, entry: &EntryView<'_>) -> Result<Outcome, Crash> {
        self.editor.apply(entry)
    }

    fn note_applying(&mut self, seq: Option<Seq>) {
        (self.note)(seq);
        self.editor.note_applying(seq);
    }
}

/// A running live session: the client, the editor and what the seat keeps for them.
struct Live<E: LiveEditor> {
    client: LiveClient<Noted<E>>,
    editor: Noted<E>,
    notices: Vec<Json>,
    /// Whether the person was told changes wait; only a change of state is told.
    paused_told: bool,
    presence_sent: Option<String>,
    presence_sent_at: Option<u64>,
    /// The person's old shown copy, written when the room archives an expired return.
    archived: Option<Checkpoint>,
}

impl<E: LiveEditor> Live<E> {
    fn forget_presence(&mut self) {
        self.presence_sent = None;
        self.presence_sent_at = None;
    }
}

/// Why a call into the seat did nothing.
pub enum SeatError {
    /// No live session runs.
    NotLive,
    /// The client refused the local change.
    Local(LocalError),
    /// The client cannot follow the room.
    Client(ClientError),
    /// The editor refused to prepare the change; the text is the editor's.
    Editor(String),
}

/// Debug leaves out the editor's text, which may name document content.
impl fmt::Debug for SeatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLive => f.write_str("NotLive"),
            Self::Local(error) => f.debug_tuple("Local").field(error).finish(),
            Self::Client(error) => f.debug_tuple("Client").field(error).finish(),
            Self::Editor(text) => f.debug_struct("Editor").field("len", &text.len()).finish(),
        }
    }
}

/// A local change that was refused, with what the client's flush produced meanwhile (to post
/// all the same).
#[derive(Debug)]
pub struct Refused {
    pub error: SeatError,
    pub out: Vec<LiveEditorMsg>,
}

impl Refused {
    fn alone(error: SeatError) -> Self {
        Self {
            error,
            out: Vec::new(),
        }
    }
}

/// Another person's place: the page's name and colour, the room's rights, and their latest
/// presence note, for the editor to resolve and draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Other {
    pub person: PagePerson,
    pub can_edit: bool,
    pub note: String,
}

/// The live seat: the live client and editor while a session runs, beside the app.
pub struct LiveSeat<A: SeatAdapter> {
    adapter: A,
    notes: Arc<dyn CrashNotes>,
    live: Option<Live<A::Editor>>,
    /// Whether the page lets this tab edit; the room decides as well.
    page_may_edit: bool,
    /// The base the editor asked for and waits for.
    expected_base: Option<(Option<String>, u64)>,
    /// Whether that base, if a checkpoint, forgets its deleted identities.
    compact_base: bool,
    people: Vec<PagePerson>,
    crashed_at: Option<u64>,
    last_state: Option<LiveEditorMsg>,
    /// The session a stopped session handed back, unshared, for the screen to show.
    finished: Option<A::Session>,
    /// Who may edit, by participant, from the room's people list.
    room_can_edit: BTreeMap<u32, bool>,
    /// Other people's latest presence notes, by participant, from the live wire.
    presence: BTreeMap<u32, String>,
}

impl<A: SeatAdapter> LiveSeat<A> {
    pub fn new(adapter: A, notes: Arc<dyn CrashNotes>) -> Self {
        Self {
            adapter,
            notes,
            live: None,
            page_may_edit: false,
            expected_base: None,
            compact_base: false,
            people: Vec::new(),
            crashed_at: None,
            last_state: Some(LiveEditorMsg::State {
                phase: "idle",
                waiting: 0,
                can_edit: false,
            }),
            finished: None,
            room_can_edit: BTreeMap::new(),
            presence: BTreeMap::new(),
        }
    }

    pub fn adapter(&self) -> &A {
        &self.adapter
    }

    pub fn adapter_mut(&mut self) -> &mut A {
        &mut self.adapter
    }

    /// The shown editor while a session runs.
    pub fn editor(&self) -> Option<&A::Editor> {
        self.live.as_ref().map(|live| &live.editor.editor)
    }

    /// The shown editor, for personal-only state such as the page shown and the selection.
    /// Shared changes go through [`Self::submit`].
    pub fn editor_mut(&mut self) -> Option<&mut A::Editor> {
        self.live.as_mut().map(|live| &mut live.editor.editor)
    }

    /// The adapter and the shown editor together, for the screen to settle what only the
    /// adapter knows about the editor.
    pub fn adapter_and_editor(&mut self) -> Option<(&mut A, &mut A::Editor)> {
        let live = self.live.as_mut()?;
        Some((&mut self.adapter, &mut live.editor.editor))
    }

    /// Whether a live session runs.
    pub fn is_active(&self) -> bool {
        self.live.is_some()
    }

    /// The position the editor stopped in before this load, from the crash note.
    pub fn crashed_at(&self) -> Option<u64> {
        self.crashed_at
    }

    /// Whether the page lets this tab edit.
    pub fn page_may_edit(&self) -> bool {
        self.page_may_edit
    }

    /// Whether the person may make shared changes: the page and the room both allow it.
    pub fn may_edit(&self) -> bool {
        self.page_may_edit
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.client.can_edit())
    }

    /// Whether the connection is not in its live phase (dropped, reconnecting, catching up).
    pub fn offline(&self) -> bool {
        self.live
            .as_ref()
            .is_some_and(|live| live.client.phase() != Phase::Live)
    }

    /// Where the client is in its session; `None` while no session runs.
    pub fn phase(&self) -> Option<Phase> {
        self.live.as_ref().map(|live| live.client.phase())
    }

    /// How many of the person's changes wait for the server.
    pub fn waiting(&self) -> usize {
        self.live.as_ref().map_or(0, |live| live.client.pending())
    }

    /// How many presence notes are kept.
    pub fn presence_count(&self) -> usize {
        self.presence.len()
    }

    /// Sends one shared change made on the screen: `prepare` makes its payload from the shown
    /// editor, with new lasting ids as it needs them. Refused, with nothing shown, when the page
    /// said this tab may only view, as well as when the room does.
    pub fn submit(
        &mut self,
        now_ms: u64,
        prepare: impl FnOnce(&mut A::Editor, &mut IdMaker<'_>) -> Result<(String, Mode), String>,
    ) -> Result<Vec<LiveEditorMsg>, Refused> {
        let may_edit = self.page_may_edit;
        let live = self
            .live
            .as_mut()
            .ok_or(Refused::alone(SeatError::NotLive))?;
        if !may_edit || (live.client.phase() == Phase::Live && !live.client.can_edit()) {
            return Err(Refused::alone(SeatError::Local(LocalError::ReadOnly)));
        }
        let client = &mut live.client;
        let prepared = prepare(&mut live.editor.editor, &mut |count| client.new_ids(count));
        let result = match prepared {
            Ok((payload, mode)) => live
                .client
                .local(&mut live.editor, payload, mode, now_ms)
                .map_err(SeatError::Local),
            Err(text) => Err(SeatError::Editor(text)),
        };
        let mut out = Vec::new();
        let outcome = match result {
            Ok(step) => {
                self.after(Ok(step), &mut out);
                Ok(())
            }
            Err(error) => Err(error),
        };
        // A held entry the flush sends counts as sent, so it reaches the page whatever
        // happened to this change.
        self.flush(now_ms, &mut out);
        match outcome {
            Ok(()) => Ok(out),
            Err(error) => Err(Refused { error, out }),
        }
    }

    /// Handles one page message at `now_ms` (a monotonic clock) and returns what to post.
    pub fn handle(&mut self, message: LivePageMsg, now_ms: u64) -> Vec<LiveEditorMsg> {
        let mut out = Vec::new();
        let tick = matches!(message, LivePageMsg::Tick);
        match message {
            LivePageMsg::Start {
                document,
                format,
                can_edit,
            } => self.start(&document, &format, can_edit, &mut out),
            LivePageMsg::People(people) => self.people = people,
            LivePageMsg::Stop => self.stop(&mut out),
            other => self.handle_live(other, now_ms, &mut out),
        }
        self.flush(now_ms, &mut out);
        let state = self.state();
        if tick || self.last_state.as_ref() != Some(&state) {
            self.last_state = Some(state.clone());
            out.push(state);
        }
        out
    }

    fn handle_live(&mut self, message: LivePageMsg, now_ms: u64, out: &mut Vec<LiveEditorMsg>) {
        let Some(live) = self.live.as_mut() else {
            if !matches!(message, LivePageMsg::Tick) {
                log::info!(
                    "live: {} before the session started; ignored",
                    message.name()
                );
            }
            return;
        };
        match message {
            LivePageMsg::Open => {
                live.forget_presence();
                out.extend(
                    live.client
                        .connected(now_ms)
                        .into_iter()
                        .map(LiveEditorMsg::Send),
                );
            }
            LivePageMsg::Closed => {
                live.forget_presence();
                live.client.disconnected(now_ms);
            }
            LivePageMsg::Frame(frame) => {
                let result = live.client.receive(&mut live.editor, &frame, now_ms);
                self.after(result.map_err(SeatError::Client), out);
            }
            LivePageMsg::Base(base) => self.load_base(base, now_ms, out),
            LivePageMsg::Tick
            | LivePageMsg::Start { .. }
            | LivePageMsg::People(_)
            | LivePageMsg::Stop => {}
        }
    }

    fn start(
        &mut self,
        document: &str,
        format: &str,
        can_edit: bool,
        out: &mut Vec<LiveEditorMsg>,
    ) {
        if self.live.is_some() {
            log::warn!("live: a second start while a session runs; ignored");
            return;
        }
        if format != self.adapter.format() {
            log::warn!("live: the page expects another format; not started");
            out.push(LiveEditorMsg::Notice(json!({ "kind": "incompatible" })));
            return;
        }
        let key = crash_note_key(self.adapter.prefix(), document);
        self.crashed_at = self
            .notes
            .read(&key)
            .and_then(|note| note.trim().parse::<u64>().ok());
        let editor = match self.adapter.load_base(BaseKind::Empty) {
            Ok(editor) => editor,
            Err(_) => {
                log::error!("live: the editor could not be made");
                out.push(LiveEditorMsg::Reset { kind: "editor" });
                return;
            }
        };
        let config = LiveConfig {
            format: self.adapter.format().to_string(),
            crashed_at: self.crashed_at.map(Seq),
        };
        let mut client = LiveClient::new(config).with_live_capabilities(true, self.adapter.build());
        if let Some(engine) = self.adapter.engine() {
            client = client.with_engine(engine);
        }
        let notes = Arc::clone(&self.notes);
        let note = Box::new(move |seq: Option<Seq>| match seq {
            Some(seq) => notes.write(&key, &seq.0.to_string()),
            None => notes.remove(&key),
        });
        self.page_may_edit = can_edit;
        self.expected_base = None;
        self.live = Some(Live {
            client,
            editor: Noted { editor, note },
            notices: Vec::new(),
            paused_told: false,
            presence_sent: None,
            presence_sent_at: None,
            archived: None,
        });
    }

    fn stop(&mut self, out: &mut Vec<LiveEditorMsg>) {
        if let Some(mut live) = self.live.take() {
            if let Some(frame) = live.client.leave() {
                out.push(LiveEditorMsg::Send(frame));
            }
            // The session comes back unshared; the screen shows it from its next frame.
            self.finished = Some(A::into_session(live.editor.editor));
        }
        self.expected_base = None;
        self.presence.clear();
        self.room_can_edit.clear();
    }

    /// The unshared session a stop handed back, once.
    pub fn take_finished(&mut self) -> Option<A::Session> {
        self.finished.take()
    }

    /// Swaps `session` with the shared one; `false` when no session runs.
    pub(crate) fn swap_session(&mut self, session: &mut A::Session) -> bool {
        match self.live.as_mut() {
            Some(live) => {
                std::mem::swap(session, A::session_mut(&mut live.editor.editor));
                true
            }
            None => false,
        }
    }

    /// Runs `f` with `session` (the shown session, lent to the screen) moved into the seat and
    /// back: a move, never a copy.
    pub fn with_session<T>(
        &mut self,
        session: &mut A::Session,
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        self.swap_session(session);
        let result = f(self);
        self.swap_session(session);
        result
    }

    /// Everyone the page named, with their colour and initials, for an editor to name holders.
    pub fn people(&self) -> &[PagePerson] {
        &self.people
    }

    /// Other people's places: those with a presence note, connected, named by the page.
    pub fn others(&self) -> Vec<Other> {
        self.people
            .iter()
            .filter_map(|person| {
                let note = self.presence.get(&person.participant)?;
                Some(Other {
                    person: person.clone(),
                    can_edit: self
                        .room_can_edit
                        .get(&person.participant)
                        .copied()
                        .unwrap_or(true),
                    note: note.clone(),
                })
            })
            .collect()
    }

    fn load_base(&mut self, base: PageBase, now_ms: u64, out: &mut Vec<LiveEditorMsg>) {
        if self.expected_base.as_ref() != Some(&(base.revision.clone(), base.at)) {
            log::warn!(
                "live: a base for position {} that was not asked for; ignored",
                base.at
            );
            return;
        }
        // No revision is the empty document, whatever bytes come with it, so a page fault
        // cannot give one client a different base.
        let kind = match (&base.revision, &base.session_data, base.stamp) {
            (None, _, _) => {
                if !base.bytes.is_empty() || base.session_data.is_some() {
                    log::warn!(
                        "live: a base with no revision carried content; the empty document is used"
                    );
                }
                BaseKind::Empty
            }
            (Some(_), Some(session_data), Some((at_ms, seed))) if !session_data.is_empty() => {
                BaseKind::Checkpoint {
                    bytes: &base.bytes,
                    session_data,
                    stamp: Stamp { at_ms, seed },
                    compact: self.compact_base,
                }
            }
            (Some(_), _, _) => BaseKind::File { bytes: &base.bytes },
        };
        let loaded = self.adapter.load_base(kind);
        let Some(live) = self.live.as_mut() else {
            return;
        };
        match loaded {
            Ok(editor) => live.editor.editor = editor,
            Err(_) => {
                log::warn!(
                    "live: the base for position {} could not be opened",
                    base.at
                );
                out.push(LiveEditorMsg::Reset { kind: "base" });
                return;
            }
        }
        self.expected_base = None;
        let result = live.client.base_ready(&mut live.editor, now_ms);
        self.after(result.map_err(SeatError::Client), out);
    }

    /// Turns one step into messages: frames to send, the base to fetch, tickets to answer,
    /// notices to show.
    fn after(&mut self, result: Result<Step, SeatError>, out: &mut Vec<LiveEditorMsg>) {
        let mut step = match result {
            Ok(step) => step,
            Err(error) => {
                let kind = reset_kind(&error);
                log::warn!("live: the editor cannot follow the room ({kind}); reconnecting");
                out.push(LiveEditorMsg::Reset { kind });
                return;
            }
        };
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if let Some(participant) = live.client.participant() {
            self.adapter.placed(&mut live.editor.editor, participant.0);
        }
        self.adapter
            .after(&mut live.editor.editor, &step, &mut live.notices);
        report_agreement(&self.adapter, live, &mut step);
        out.extend(step.send.iter().cloned().map(LiveEditorMsg::Send));
        let mut returned: Option<usize> = None;
        for event in &step.events {
            match event {
                Event::LoadBase {
                    revision,
                    at,
                    compact,
                } => {
                    self.expected_base = Some((revision.clone(), at.0));
                    self.compact_base = *compact;
                    out.push(LiveEditorMsg::Load {
                        revision: revision.clone(),
                        at: at.0,
                    });
                }
                Event::CheckpointRequested { .. } | Event::VerifyRequested { .. } => {
                    if let Some(answer) = answer_ticket(&self.adapter, live, event) {
                        out.extend(answer);
                    }
                }
                Event::ArchiveReturn { .. } => {
                    // The room keeps the person's old copy below the current file: it carries
                    // no identity data, so it is never loaded as a base.
                    let at = live.client.agreed_seq();
                    live.archived = self
                        .adapter
                        .checkpoint(Agreed::Editor(&live.editor.editor), at)
                        .ok()
                        .map(|copy| Checkpoint {
                            session_data: Vec::new(),
                            ..copy
                        });
                    live.notices.push(json!({ "kind": "archived_return" }));
                }
                Event::Applied {
                    own: true, effect, ..
                } => {
                    if let Some(count) = returned.as_mut()
                        && matches!(effect, collab_live::client::Effect::NoEffect { .. })
                    {
                        *count = count.saturating_add(1);
                    }
                }
                Event::Refused { reason, .. } => live.notices.push(refused_notice(*reason)),
                Event::DroppedPending { count } if *count > 0 => {
                    live.notices.push(refused_notice(RefusedReason::ReadOnly))
                }
                Event::Returned { .. } => {
                    returned = Some(0);
                    live.forget_presence();
                }
                Event::AccessChanged { can_edit } => live
                    .notices
                    .push(json!({ "kind": "read_only", "read_only": !can_edit })),
                Event::ChangesPaused { entries, bytes } => {
                    if !std::mem::replace(&mut live.paused_told, true) {
                        live.notices
                            .push(json!({ "kind": "paused", "entries": entries, "bytes": bytes }));
                    }
                }
                Event::ChangesResumed => {
                    if std::mem::replace(&mut live.paused_told, false) {
                        live.notices.push(json!({ "kind": "resumed" }));
                    }
                }
                Event::CannotOpen { .. } => live.notices.push(json!({ "kind": "cannot_open" })),
                Event::Incompatible { .. } => live.notices.push(json!({ "kind": "incompatible" })),
                Event::BuildRefused => live.notices.push(json!({ "kind": "build_refused" })),
                Event::EngineMismatch { .. } => {
                    live.notices.push(json!({ "kind": "engine_mismatch" }))
                }
                Event::Removed { .. } => live.notices.push(json!({ "kind": "removed" })),
                Event::Returning { participant } => {
                    live.notices
                        .push(json!({ "kind": "others_returning", "participant": participant.0 }));
                }
                Event::Expired => out.push(LiveEditorMsg::Reset { kind: "expired" }),
                // The room cannot take this join now: the client is offline with its waiting
                // work kept; the page waits and joins again.
                Event::Unavailable { .. } => out.push(LiveEditorMsg::Reset {
                    kind: "unavailable",
                }),
                Event::People(people) => {
                    self.room_can_edit = people
                        .iter()
                        .map(|person| (person.participant.0, person.can_edit))
                        .collect();
                    // A person whose connection dropped is shown nowhere at once.
                    let connected: Vec<u32> = people
                        .iter()
                        .filter(|person| person.connected)
                        .map(|person| person.participant.0)
                        .collect();
                    self.presence
                        .retain(|participant, _| connected.contains(participant));
                }
                Event::Presence {
                    participant,
                    payload,
                } => match payload {
                    // Bounded: a room holds at most MAX_PEOPLE people, so a flood of notes for
                    // other participant numbers cannot grow the map.
                    Some(note) => {
                        if self.presence.len() < MAX_PEOPLE
                            || self.presence.contains_key(&participant.0)
                        {
                            self.presence.insert(participant.0, note.clone());
                        }
                    }
                    None => {
                        self.presence.remove(&participant.0);
                    }
                },
                _ => {}
            }
        }
        if let Some(not_applied) = returned {
            live.notices
                .push(json!({ "kind": "returned", "not_applied": not_applied }));
        }
    }

    /// Frames waiting in the client (heartbeats, unsent changes, presence) and notices for the
    /// page.
    fn flush(&mut self, now_ms: u64, out: &mut Vec<LiveEditorMsg>) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        out.extend(
            live.client
                .tick(now_ms)
                .into_iter()
                .map(LiveEditorMsg::Send),
        );
        if let Some(frame) = presence_frame(&self.adapter, live, now_ms) {
            out.push(LiveEditorMsg::Send(frame));
        }
        out.extend(live.notices.drain(..).map(LiveEditorMsg::Notice));
    }

    fn state(&self) -> LiveEditorMsg {
        match &self.live {
            None => LiveEditorMsg::State {
                phase: "idle",
                waiting: 0,
                can_edit: false,
            },
            Some(live) => LiveEditorMsg::State {
                phase: phase_name(live.client.phase()),
                waiting: live.client.pending(),
                can_edit: self.page_may_edit && live.client.can_edit(),
            },
        }
    }
}

/// The agreed state at `at` as the adapter sees it.
fn agreed<'a, E: LiveEditor>(live: &'a Live<E>, at: Seq) -> Result<Agreed<'a, E>, ClientError> {
    Ok(match live.client.agreed_snapshot(&live.editor, at)? {
        AgreedSnapshot::Editor(noted) => Agreed::Editor(&noted.editor),
        AgreedSnapshot::Saved(saved) => Agreed::Saved(saved),
    })
}

/// Reports the entered digest when the agreed state has just reached a non-zero multiple of
/// [`AGREEMENT_EVERY`]: the room compares editors' reports there and resyncs one that
/// disagrees. Only an editing, live client reports, and only exactly at that position.
fn report_agreement<A: SeatAdapter>(adapter: &A, live: &Live<A::Editor>, step: &mut Step) {
    let at = live.client.agreed_seq();
    let reached = step
        .events
        .iter()
        .any(|event| matches!(event, Event::Applied { seq, .. } if *seq == at));
    if !reached
        || at.0 == 0
        || !at.0.is_multiple_of(AGREEMENT_EVERY)
        || !live.client.can_edit()
        || live.client.phase() != Phase::Live
    {
        return;
    }
    let Ok(state) = agreed(live, at) else { return };
    if let Some(entered) = adapter.entered(state, at)
        && let Ok(frame) = live.client.fingerprint(at, entered)
    {
        step.send.push(frame);
    }
}

/// Answers a checkpoint or verify ticket from the exact agreed state at its position. A failure
/// is answered with the `checkpoint_failed` frame only.
fn answer_ticket<A: SeatAdapter>(
    adapter: &A,
    live: &Live<A::Editor>,
    event: &Event,
) -> Option<Vec<LiveEditorMsg>> {
    let failed = |ticket| {
        log::warn!("live: a checkpoint ticket could not be honoured");
        serde_json::to_string(&LiveClientMsg::CheckpointFailed { ticket })
            .ok()
            .map(LiveEditorMsg::Send)
            .into_iter()
            .collect()
    };
    let write = |ticket: String, at: Seq, base: Option<String>, checkpoint: Checkpoint| {
        vec![LiveEditorMsg::Checkpoint {
            ticket,
            at: at.0,
            base,
            sha256: hex(&checkpoint.sha256),
            bytes: checkpoint.bytes,
            session_data: checkpoint.session_data,
        }]
    };
    if let Event::CheckpointRequested {
        ticket,
        at,
        base,
        major: Some(MajorReason::ReturningClientArchive),
    } = event
    {
        // The room keeps the person's old copy below the current file: answer with the copy
        // written when the return was archived, never the agreed state.
        return Some(match live.archived.clone() {
            Some(copy) => write(ticket.to_string(), *at, base.clone(), copy),
            None => failed(*ticket),
        });
    }
    let (ticket, at, writes, base) = match event {
        Event::CheckpointRequested {
            ticket, at, base, ..
        } => (*ticket, *at, true, base.clone()),
        Event::VerifyRequested { ticket, at, base } => (*ticket, *at, false, base.clone()),
        _ => return None,
    };
    let Some(checkpoint) = agreed(live, at)
        .ok()
        .and_then(|state| adapter.checkpoint(state, at).ok())
    else {
        return Some(failed(ticket));
    };
    Some(if writes {
        write(ticket.to_string(), at, base, checkpoint)
    } else {
        vec![LiveEditorMsg::Hash {
            ticket: ticket.to_string(),
            at: at.0,
            sha256: hex(&checkpoint.sha256),
            session_sha256: hex(&checkpoint.session_sha256),
        }]
    })
}

/// The frame carrying the person's presence note when it changed since the last one sent, at
/// most one every [`MIN_PRESENCE_INTERVAL_MS`]. Presence is best effort: a note over the wire's
/// limit is dropped quietly.
fn presence_frame<A: SeatAdapter>(
    adapter: &A,
    live: &mut Live<A::Editor>,
    now_ms: u64,
) -> Option<String> {
    // Before the client is live there is no place to show, and the editor may still be the
    // blank one from before the base.
    if live.client.phase() != Phase::Live {
        return None;
    }
    let note = adapter.presence(&live.editor.editor)?;
    if live.presence_sent.as_deref() == Some(note.as_str()) {
        return None;
    }
    // A clock that went back counts as the interval having passed, so presence never freezes.
    if live
        .presence_sent_at
        .is_some_and(|sent| now_ms >= sent && now_ms - sent < MIN_PRESENCE_INTERVAL_MS)
    {
        return None;
    }
    live.presence_sent = Some(note.clone());
    live.presence_sent_at = Some(now_ms);
    match live.client.presence(note) {
        Ok(frame) => frame,
        Err(error) => {
            log::debug!("live: a presence note was not sent: {error}");
            None
        }
    }
}

fn refused_notice(reason: RefusedReason) -> Json {
    json!({ "kind": "change_refused", "reason": reason })
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// The kind of an error that makes the page reconnect; never its text.
fn reset_kind(error: &SeatError) -> &'static str {
    match error {
        SeatError::Client(ClientError::Malformed { .. }) => "malformed",
        SeatError::Client(ClientError::OutOfOrder { .. }) => "out_of_order",
        SeatError::Client(ClientError::Desync(_)) => "desync",
        SeatError::Client(ClientError::AgreedUnavailable { .. }) => "agreed_unavailable",
        _ => "editor",
    }
}

fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Offline => "offline",
        Phase::Joining => "joining",
        Phase::LoadingBase => "loading_base",
        Phase::CatchingUp => "catching_up",
        Phase::Live => "live",
        Phase::Resyncing => "resyncing",
        Phase::Stalled { .. } => "stalled",
        Phase::Closed => "closed",
    }
}
