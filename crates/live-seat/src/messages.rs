//! The messages between the page and the editor, and their bounds.

use std::fmt;

use serde_json::{Value as Json, json};

/// The largest server frame taken from the page.
pub const MAX_FRAME_BYTES: usize = 2 << 20;
/// The largest base file taken from the page, as for an ordinary open.
pub const MAX_BASE_BYTES: usize = 512 << 20;
/// The largest identity data a checkpoint base carries.
pub const MAX_SESSION_DATA_BYTES: usize = 8 << 20;
/// The most people a people list may name.
pub const MAX_PEOPLE: usize = 256;
/// The longest document id.
pub const MAX_DOCUMENT_ID_CHARS: usize = 128;
/// The longest stored revision name.
pub const MAX_REVISION_CHARS: usize = 128;
/// The longest person's name.
pub const MAX_NAME_CHARS: usize = 200;
/// The longest initials.
pub const MAX_INITIALS_CHARS: usize = 8;
/// The longest colour.
pub const MAX_COLOUR_CHARS: usize = 32;
/// The longest format name.
const MAX_FORMAT_CHARS: usize = 64;

/// What every live message's `type` carries after the editor's prefix.
const LIVE_INFIX: &str = ":live-";

/// A message from the page.
pub enum LivePageMsg {
    Start {
        document: String,
        format: String,
        can_edit: bool,
    },
    Open,
    Closed,
    Frame(String),
    Tick,
    Base(PageBase),
    People(Vec<PagePerson>),
    Stop,
}

/// Debug names the message and sizes, never a frame, a name or file content.
impl fmt::Debug for LivePageMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start {
                document,
                format,
                can_edit,
            } => f
                .debug_struct("Start")
                .field("document_len", &document.len())
                .field("format", format)
                .field("can_edit", can_edit)
                .finish(),
            Self::Open => f.write_str("Open"),
            Self::Closed => f.write_str("Closed"),
            Self::Frame(frame) => f.debug_struct("Frame").field("len", &frame.len()).finish(),
            Self::Tick => f.write_str("Tick"),
            Self::Base(base) => f
                .debug_struct("Base")
                .field("at", &base.at)
                .field("bytes", &base.bytes.len())
                .field("session_data", &base.session_data.as_ref().map(Vec::len))
                .finish(),
            Self::People(people) => f.debug_list().entries(people).finish(),
            Self::Stop => f.write_str("Stop"),
        }
    }
}

impl LivePageMsg {
    /// The message's name, for log lines.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Start { .. } => "start",
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Frame(_) => "frame",
            Self::Tick => "tick",
            Self::Base(_) => "base",
            Self::People(_) => "people",
            Self::Stop => "stop",
        }
    }
}

/// The base the editor asked for.
pub struct PageBase {
    pub revision: Option<String>,
    pub at: u64,
    pub bytes: Vec<u8>,
    pub session_data: Option<Vec<u8>>,
    /// The checkpoint's stamp (`at_ms`, `seed`), given with its session data.
    pub stamp: Option<(i64, u32)>,
}

/// One person in the room, as the page names them.
#[derive(Clone, PartialEq, Eq)]
pub struct PagePerson {
    pub participant: u32,
    pub name: String,
    pub initials: String,
    pub colour: String,
    pub connected: bool,
}

/// Debug shows lengths in place of the name and initials.
impl fmt::Debug for PagePerson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagePerson")
            .field("participant", &self.participant)
            .field("name_len", &self.name.chars().count())
            .field("initials_len", &self.initials.chars().count())
            .field("connected", &self.connected)
            .finish()
    }
}

/// The binary fields of a page message, taken from the JavaScript object apart from the rest
/// (they are never turned into JSON).
#[derive(Default)]
pub struct PageBinaries {
    pub bytes: Option<Vec<u8>>,
    pub session_data: Option<Vec<u8>>,
}

/// Why a live message was refused. Names the field only, never its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveMsgError {
    Invalid(&'static str),
    TooLarge(&'static str),
}

impl fmt::Display for LiveMsgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(field) => write!(f, "invalid `{field}`"),
            Self::TooLarge(field) => write!(f, "`{field}` is too large"),
        }
    }
}

/// Whether a message's `type` is a live message of the editor with `prefix`.
pub fn is_live_type(prefix: &str, kind: &str) -> bool {
    live_kind(prefix, kind).is_some()
}

/// The part of `kind` after `<prefix>:live-`.
fn live_kind<'a>(prefix: &str, kind: &'a str) -> Option<&'a str> {
    kind.strip_prefix(prefix)?.strip_prefix(LIVE_INFIX)
}

/// Refuses a base over the limits before its bytes are copied (sizes as the browser reports them).
pub fn check_base_sizes(bytes: f64, session_data: Option<f64>) -> Result<(), LiveMsgError> {
    if !(0.0..=MAX_BASE_BYTES as f64).contains(&bytes) {
        return Err(LiveMsgError::TooLarge("bytes"));
    }
    if session_data.is_some_and(|len| !(0.0..=MAX_SESSION_DATA_BYTES as f64).contains(&len)) {
        return Err(LiveMsgError::TooLarge("sessionData"));
    }
    Ok(())
}

/// Reads one page message for the editor with `prefix`. `Ok(None)` for anything that is not a
/// known live message of that editor, which is ignored; `Err` for a live message whose fields are
/// missing, malformed or over a limit.
pub fn parse_page_msg(
    prefix: &str,
    data: &Json,
    binaries: PageBinaries,
) -> Result<Option<LivePageMsg>, LiveMsgError> {
    let Some(kind) = data
        .get("type")
        .and_then(Json::as_str)
        .and_then(|kind| live_kind(prefix, kind))
    else {
        return Ok(None);
    };
    let message = match kind {
        "start" => LivePageMsg::Start {
            document: document_id(data)?,
            format: text(data, "format", MAX_FORMAT_CHARS)?,
            can_edit: data
                .get("canEdit")
                .and_then(Json::as_bool)
                .ok_or(LiveMsgError::Invalid("canEdit"))?,
        },
        "open" => LivePageMsg::Open,
        "closed" => LivePageMsg::Closed,
        "tick" => LivePageMsg::Tick,
        "stop" => LivePageMsg::Stop,
        "frame" => {
            let frame = data
                .get("frame")
                .and_then(Json::as_str)
                .ok_or(LiveMsgError::Invalid("frame"))?;
            if frame.len() > MAX_FRAME_BYTES {
                return Err(LiveMsgError::TooLarge("frame"));
            }
            LivePageMsg::Frame(frame.to_string())
        }
        "base" => LivePageMsg::Base(base(data, binaries)?),
        "people" => LivePageMsg::People(people(data)?),
        _ => return Ok(None),
    };
    Ok(Some(message))
}

fn text(data: &Json, field: &'static str, max_chars: usize) -> Result<String, LiveMsgError> {
    let value = data
        .get(field)
        .and_then(Json::as_str)
        .ok_or(LiveMsgError::Invalid(field))?;
    if value.chars().count() > max_chars {
        return Err(LiveMsgError::TooLarge(field));
    }
    Ok(value.to_string())
}

/// A document id names a storage key: letters, digits, `-` and `_` only.
fn document_id(data: &Json) -> Result<String, LiveMsgError> {
    let id = text(data, "document", MAX_DOCUMENT_ID_CHARS)?;
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(LiveMsgError::Invalid("document"));
    }
    Ok(id)
}

fn base(data: &Json, binaries: PageBinaries) -> Result<PageBase, LiveMsgError> {
    let revision = match data.get("revision") {
        None | Some(Json::Null) => None,
        Some(_) => Some(text(data, "revision", MAX_REVISION_CHARS)?),
    };
    let at = data
        .get("at")
        .and_then(Json::as_u64)
        .ok_or(LiveMsgError::Invalid("at"))?;
    let bytes = binaries.bytes.ok_or(LiveMsgError::Invalid("bytes"))?;
    check_base_sizes(
        bytes.len() as f64,
        binaries.session_data.as_ref().map(|data| data.len() as f64),
    )?;
    let stamp = match data.get("stamp") {
        None | Some(Json::Null) => None,
        Some(stamp) => {
            let at_ms = stamp
                .get("atMs")
                .and_then(Json::as_i64)
                .ok_or(LiveMsgError::Invalid("stamp"))?;
            let seed = stamp
                .get("seed")
                .and_then(Json::as_u64)
                .and_then(|seed| u32::try_from(seed).ok())
                .ok_or(LiveMsgError::Invalid("stamp"))?;
            Some((at_ms, seed))
        }
    };
    // A stamp comes with identity data: one without it is a checkpoint that lost its data on the
    // way, refused rather than loaded as a file with fresh identities.
    if binaries.session_data.is_none() && stamp.is_some() {
        return Err(LiveMsgError::Invalid("stamp"));
    }
    // Empty session data is a re-stored file with no identities: a file base, which needs no
    // stamp.
    let session_data = binaries.session_data.filter(|data| !data.is_empty());
    if session_data.is_some() && stamp.is_none() {
        return Err(LiveMsgError::Invalid("stamp"));
    }
    let stamp = if session_data.is_some() { stamp } else { None };
    Ok(PageBase {
        revision,
        at,
        bytes,
        session_data,
        stamp,
    })
}

fn people(data: &Json) -> Result<Vec<PagePerson>, LiveMsgError> {
    let list = data
        .get("people")
        .and_then(Json::as_array)
        .ok_or(LiveMsgError::Invalid("people"))?;
    if list.len() > MAX_PEOPLE {
        return Err(LiveMsgError::TooLarge("people"));
    }
    list.iter()
        .map(|person| {
            Ok(PagePerson {
                participant: person
                    .get("participant")
                    .and_then(Json::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or(LiveMsgError::Invalid("participant"))?,
                name: text(person, "name", MAX_NAME_CHARS)?,
                initials: text(person, "initials", MAX_INITIALS_CHARS)?,
                colour: text(person, "colour", MAX_COLOUR_CHARS)?,
                connected: person
                    .get("connected")
                    .and_then(Json::as_bool)
                    .ok_or(LiveMsgError::Invalid("connected"))?,
            })
        })
        .collect()
}

/// A message to the page.
#[derive(Clone, PartialEq, Eq)]
pub enum LiveEditorMsg {
    Send(String),
    Reset {
        kind: &'static str,
    },
    Load {
        revision: Option<String>,
        at: u64,
    },
    Checkpoint {
        ticket: String,
        at: u64,
        base: Option<String>,
        bytes: Vec<u8>,
        session_data: Vec<u8>,
        sha256: String,
    },
    Hash {
        ticket: String,
        at: u64,
        sha256: String,
        session_sha256: String,
    },
    /// One notice to show, `{ kind, ... }`.
    Notice(Json),
    State {
        phase: &'static str,
        waiting: usize,
        can_edit: bool,
    },
}

/// Debug names the message, positions and sizes; frames, notices and file content are left out.
impl fmt::Debug for LiveEditorMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Send(frame) => f.debug_struct("Send").field("len", &frame.len()).finish(),
            Self::Reset { kind } => f.debug_struct("Reset").field("kind", kind).finish(),
            Self::Load { at, .. } => f.debug_struct("Load").field("at", at).finish(),
            Self::Checkpoint {
                at,
                bytes,
                session_data,
                ..
            } => f
                .debug_struct("Checkpoint")
                .field("at", at)
                .field("bytes", &bytes.len())
                .field("session_data", &session_data.len())
                .finish(),
            Self::Hash { at, .. } => f.debug_struct("Hash").field("at", at).finish(),
            Self::Notice(notice) => f
                .debug_struct("Notice")
                .field("kind", &notice.get("kind").and_then(Json::as_str))
                .finish(),
            Self::State {
                phase,
                waiting,
                can_edit,
            } => f
                .debug_struct("State")
                .field("phase", phase)
                .field("waiting", waiting)
                .field("can_edit", can_edit)
                .finish(),
        }
    }
}

impl LiveEditorMsg {
    /// The message's `type` for the editor with `prefix`.
    pub fn kind(&self, prefix: &str) -> String {
        let kind = match self {
            Self::Send(_) => "send",
            Self::Reset { .. } => "reset",
            Self::Load { .. } => "load",
            Self::Checkpoint { .. } => "checkpoint",
            Self::Hash { .. } => "hash",
            Self::Notice(_) => "notice",
            Self::State { .. } => "state",
        };
        format!("{prefix}{LIVE_INFIX}{kind}")
    }

    /// The message's fields other than `type` and its binary ones.
    pub fn fields(&self) -> Json {
        match self {
            Self::Send(frame) => json!({ "frame": frame }),
            Self::Reset { kind } => json!({ "kind": kind }),
            Self::Load { revision, at } => json!({ "revision": revision, "at": at }),
            Self::Checkpoint {
                ticket,
                at,
                base,
                sha256,
                ..
            } => {
                json!({ "ticket": ticket, "at": at, "base": base, "sha256": sha256 })
            }
            Self::Hash {
                ticket,
                at,
                sha256,
                session_sha256,
            } => {
                json!({ "ticket": ticket, "at": at, "sha256": sha256, "sessionSha256": session_sha256 })
            }
            Self::Notice(notice) => json!({ "notice": notice }),
            Self::State {
                phase,
                waiting,
                can_edit,
            } => json!({ "phase": phase, "waiting": waiting, "canEdit": can_edit }),
        }
    }

    /// The binary fields, posted as `Uint8Array`s.
    pub fn binaries(&self) -> Vec<(&'static str, &[u8])> {
        match self {
            Self::Checkpoint {
                bytes,
                session_data,
                ..
            } => vec![
                ("bytes", bytes.as_slice()),
                ("sessionData", session_data.as_slice()),
            ],
            _ => Vec::new(),
        }
    }
}

/// Whether a `message` event is heard: from the parent window, on this window's own origin.
pub fn accepts_message(event_origin: &str, own_origin: &str, from_parent: bool) -> bool {
    from_parent && event_origin == own_origin
}
