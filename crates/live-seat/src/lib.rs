//! The live seat: what every co-authoring editor runs between a ShareCraft page and the shared
//! live client.
//!
//! The page owns the socket, the back-off and the HTTP calls; the editor owns the live client.
//! Every message goes between same-origin windows by `postMessage`, its `type` named
//! `<prefix>:live-<kind>`, where the prefix is the editor's (`gridcraft`, `pdfcraft`). The editor
//! hears only its parent, on its own origin ([`accepts_message`]).
//!
//! Page to editor:
//! - `live-start` `{ document, format, canEdit }`: begin a live session for the document.
//! - `live-open`, `live-closed`: the socket opened or closed.
//! - `live-frame` `{ frame }`: one server frame as text, at most [`MAX_FRAME_BYTES`].
//! - `live-tick`: sent every minute and on visibility change; answered with a state.
//! - `live-base` `{ revision, at, bytes, sessionData, stamp: { atMs, seed } }`: the base the
//!   editor asked for; `sessionData` and `stamp` come together, for a checkpoint.
//! - `live-people` `{ people: [{ participant, name, initials, colour, connected }] }`, at most
//!   [`MAX_PEOPLE`].
//! - `live-stop`: leave now.
//!
//! Editor to page:
//! - `live-send` `{ frame }`: send this frame on the socket.
//! - `live-reset` `{ kind }`: close and reconnect after back-off; only the error's kind.
//! - `live-load` `{ revision, at }`: fetch this base and send `live-base`.
//! - `live-checkpoint` `{ ticket, at, base, bytes, sessionData, sha256 }`: upload it.
//! - `live-hash` `{ ticket, at, sha256, sessionSha256 }`: report the verifying hashes.
//! - `live-notice` `{ notice }`: one notice to show, `{ kind, ... }`.
//! - `live-state` `{ phase, waiting, canEdit }`: answers every tick, and is sent on a change.
//!
//! Frames, ticks and tickets are handled in the message handler ([`LiveSeat::handle`]), never
//! waiting for the screen to draw, so a hidden tab keeps its place and stays up to date.
//!
//! What is particular to one editor (its document, its bases and checkpoints, its presence
//! note) sits behind [`SeatAdapter`]. Nothing here logs a name, a frame, a payload or typed
//! text: log lines name kinds and positions.
#![forbid(unsafe_code)]

mod core;
mod messages;
mod queue;
mod seat;

pub use crate::core::LiveCore;
pub use crate::messages::{
    LiveEditorMsg, LiveMsgError, LivePageMsg, MAX_BASE_BYTES, MAX_COLOUR_CHARS,
    MAX_DOCUMENT_ID_CHARS, MAX_FRAME_BYTES, MAX_INITIALS_CHARS, MAX_NAME_CHARS, MAX_PEOPLE,
    MAX_REVISION_CHARS, MAX_SESSION_DATA_BYTES, PageBase, PageBinaries, PagePerson,
    accepts_message, check_base_sizes, is_live_type, parse_page_msg,
};
pub use crate::queue::{MAX_QUEUED, MAX_QUEUED_BYTES, Overloaded, PageQueue};
pub use crate::seat::{
    Agreed, BaseKind, Checkpoint, CrashNotes, IdMaker, LiveSeat, MIN_PRESENCE_INTERVAL_MS, Other,
    Refused, SeatAdapter, SeatError, crash_note_key,
};
