//! The seat and its core, driven by page messages, on collab-live's stand-in document.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use collab_core::ids::Seq;
use collab_live::client::{MAX_ENTRIES_PER_WINDOW, Mode};
use collab_live::stand_in::{StandIn, StandInOp};
use live_seat::{
    Agreed, BaseKind, Checkpoint, CrashNotes, LiveCore, LiveEditorMsg, LivePageMsg, LiveSeat,
    MAX_FRAME_BYTES, MAX_PEOPLE, MAX_QUEUED_BYTES, PageBase, PagePerson, PageQueue, SeatAdapter,
    SeatError, crash_note_key,
};
use serde_json::{Value as Json, json};

const DOCUMENT: &str = "doc-1";
const FORMAT: &str = "standin/1";

/// A seat adapter on the stand-in document: a file base is the bytes `file`, a checkpoint's
/// identity data is `ids`, and a checkpoint's bytes are its lines.
struct Lines {
    device: String,
    note: Option<String>,
    /// The position of the last checkpoint asked for.
    checkpoint_at: std::cell::Cell<Option<u64>>,
    /// The participant number the seat last told the editor.
    placed: Option<u32>,
}

impl Lines {
    fn new(device: &str) -> Self {
        Self {
            device: device.into(),
            note: None,
            checkpoint_at: std::cell::Cell::new(None),
            placed: None,
        }
    }
}

/// A stand-in for a hash: the bytes folded into 32.
fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (at, byte) in bytes.iter().enumerate() {
        out[at % 32] = out[at % 32].wrapping_mul(31).wrapping_add(*byte);
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl SeatAdapter for Lines {
    type Editor = StandIn;
    type Session = StandIn;

    fn prefix(&self) -> &'static str {
        "pdfcraft"
    }

    fn format(&self) -> &'static str {
        FORMAT
    }

    fn load_base(&mut self, base: BaseKind<'_>) -> Result<StandIn, String> {
        match base {
            BaseKind::Empty => Ok(StandIn::new(&self.device)),
            BaseKind::File { bytes } if bytes == b"file" => Ok(StandIn::new(&self.device)),
            BaseKind::Checkpoint { session_data, .. } if session_data == b"ids" => {
                Ok(StandIn::new(&self.device))
            }
            _ => Err("not a base".into()),
        }
    }

    fn checkpoint(&self, state: Agreed<'_, StandIn>, at: Seq) -> Result<Checkpoint, String> {
        self.checkpoint_at.set(Some(at.0));
        let doc = match state {
            Agreed::Editor(editor) => editor,
            Agreed::Saved(saved) => saved,
        };
        let bytes = doc.lines().join("\n").into_bytes();
        Ok(Checkpoint {
            sha256: digest(&bytes),
            entered: digest(&bytes),
            session_sha256: digest(b"ids"),
            session_data: b"ids".to_vec(),
            bytes,
        })
    }

    fn placed(&mut self, _editor: &mut StandIn, participant: u32) {
        self.placed = Some(participant);
    }

    fn presence(&self, _editor: &StandIn) -> Option<String> {
        self.note.clone()
    }

    fn session_mut(editor: &mut StandIn) -> &mut StandIn {
        editor
    }

    fn into_session(editor: StandIn) -> StandIn {
        editor
    }
}

#[derive(Default)]
struct MemoryNotes {
    notes: Mutex<BTreeMap<String, String>>,
    writes: Mutex<Vec<(String, Option<String>)>>,
}

impl CrashNotes for MemoryNotes {
    fn read(&self, key: &str) -> Option<String> {
        self.notes.lock().unwrap().get(key).cloned()
    }

    fn write(&self, key: &str, value: &str) {
        self.notes
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_string());
        self.writes
            .lock()
            .unwrap()
            .push((key.to_string(), Some(value.to_string())));
    }

    fn remove(&self, key: &str) {
        self.notes.lock().unwrap().remove(key);
        self.writes.lock().unwrap().push((key.to_string(), None));
    }
}

type Seat = LiveSeat<Lines>;

fn sends(out: &[LiveEditorMsg]) -> Vec<Json> {
    out.iter()
        .filter_map(|message| match message {
            LiveEditorMsg::Send(frame) => serde_json::from_str(frame).ok(),
            _ => None,
        })
        .collect()
}

fn notices(out: &[LiveEditorMsg]) -> Vec<Json> {
    out.iter()
        .filter_map(|message| match message {
            LiveEditorMsg::Notice(notice) => Some(notice.clone()),
            _ => None,
        })
        .collect()
}

fn start_msg(can_edit: bool) -> LivePageMsg {
    LivePageMsg::Start {
        document: DOCUMENT.into(),
        format: FORMAT.into(),
        can_edit,
    }
}

/// A started seat whose socket opened; returns it with its client id from the join frame.
fn opened(device: &str, notes: Arc<MemoryNotes>, now: u64) -> (Seat, String) {
    let mut seat = LiveSeat::new(Lines::new(device), notes);
    let out = seat.handle(start_msg(true), now);
    assert!(
        sends(&out).is_empty(),
        "nothing is sent before the socket opens"
    );
    let out = seat.handle(LivePageMsg::Open, now + 1);
    let join = sends(&out)
        .into_iter()
        .find(|frame| frame["type"] == "live_join")
        .expect("the open socket carries a join");
    assert_eq!(join["format"], FORMAT);
    (seat, join["client"].as_str().unwrap().to_string())
}

fn joined(participant: u32, place: &str) -> String {
    json!({
        "type":"live_joined",
        "session":"00000000-0000-0000-0000-00000000005e",
        "participant":participant,
        "place":{"is":place},
        "can_edit":true,
        "heartbeat_ms":60_000,
        "people":[]
    })
    .to_string()
}

/// Joins the seat and leaves it waiting for the base at position 0 of `revision`.
fn awaiting_base(seat: &mut Seat, participant: u32, revision: Option<&str>, now: u64) {
    seat.handle(LivePageMsg::Frame(joined(participant, "new")), now);
    let catchup = json!({"type":"catchup","base":0,"revision":revision,"from":0,"head":0});
    let out = seat.handle(LivePageMsg::Frame(catchup.to_string()), now + 1);
    assert!(
        out.iter()
            .any(|message| matches!(message, LiveEditorMsg::Load { at: 0, .. })),
        "{out:?}"
    );
}

/// Joins the seat as `participant` and loads the stored file as its base.
fn join_live(seat: &mut Seat, participant: u32, now: u64) {
    awaiting_base(seat, participant, Some("r1"), now);
    let base = PageBase {
        revision: Some("r1".into()),
        at: 0,
        bytes: b"file".to_vec(),
        session_data: None,
        stamp: None,
    };
    seat.handle(LivePageMsg::Base(base), now + 2);
    assert_eq!(phase(seat, now + 3), "live");
}

fn phase(seat: &mut Seat, now: u64) -> &'static str {
    seat.handle(LivePageMsg::Tick, now)
        .iter()
        .find_map(|message| match message {
            LiveEditorMsg::State { phase, .. } => Some(*phase),
            _ => None,
        })
        .unwrap()
}

/// Adds a line at the end through the seat.
fn add_line(
    seat: &mut Seat,
    text: &str,
    now: u64,
) -> Result<Vec<LiveEditorMsg>, live_seat::Refused> {
    let text = text.to_string();
    seat.submit(now, move |_, ids| {
        let id = ids(1).map_err(|error| error.to_string())?;
        Ok((
            StandIn::op(&StandInOp::Insert {
                before: None,
                id,
                text,
            }),
            Mode::ShowAtOnce,
        ))
    })
}

fn other_entry(seq: u64, participant: u32, client: &str, sent: &Json) -> String {
    json!({
        "type":"entry",
        "entry":{
            "seq":seq,
            "at_ms":1_795_219_200_000_i64,
            "seed":7,
            "kind":"change",
            "participant":participant,
            "client":client,
            "local":sent["local"],
            "seen":sent["seen"],
            "payload":sent["payload"],
            "cancelled":false
        }
    })
    .to_string()
}

/// Alice (participant 2) adds the line "41"; the server's ordered entry for it.
fn alices_entry(now: u64) -> String {
    let (mut alice, client) = opened("alice", Arc::default(), now);
    join_live(&mut alice, 2, now);
    let out = add_line(&mut alice, "41", now + 10).unwrap();
    let sent = sends(&out)
        .into_iter()
        .find(|frame| frame["type"] == "entry")
        .unwrap();
    other_entry(1, 2, &client, &sent)
}

fn lines(seat: &Seat) -> Vec<String> {
    seat.editor().unwrap().lines()
}

#[test]
fn unknown_live_messages_before_the_start_are_dropped() {
    let mut seat = LiveSeat::new(Lines::new("a"), Arc::new(MemoryNotes::default()));
    assert!(
        seat.handle(LivePageMsg::Frame("{}".into()), 1).is_empty(),
        "a frame before the start is dropped"
    );
    assert!(seat.handle(LivePageMsg::Open, 2).is_empty());
}

#[test]
fn another_format_is_not_started() {
    let mut seat = LiveSeat::new(Lines::new("a"), Arc::new(MemoryNotes::default()));
    let out = seat.handle(
        LivePageMsg::Start {
            document: DOCUMENT.into(),
            format: "gridcraft/1".into(),
            can_edit: true,
        },
        1,
    );
    assert_eq!(notices(&out), vec![json!({"kind":"incompatible"})]);
    assert!(!seat.is_active());
}

#[test]
fn checkpoint_message_names_ticket_position_and_hash() {
    let (mut seat, _) = opened("a", Arc::default(), 10);
    join_live(&mut seat, 3, 10);
    let expected = seat
        .adapter()
        .checkpoint(Agreed::Editor(seat.editor().unwrap()), Seq(0))
        .unwrap();
    let ticket = "00000000-0000-0000-0000-0000000000a1";
    let write = json!({"type":"checkpoint_ticket","ticket":ticket,"purpose":"write","at":0,"base":"r1","major":null});
    let out = seat.handle(LivePageMsg::Frame(write.to_string()), 20);
    let posted = out
        .iter()
        .find(|message| matches!(message, LiveEditorMsg::Checkpoint { .. }))
        .expect("a write ticket posts the checkpoint");
    match posted {
        LiveEditorMsg::Checkpoint {
            ticket: named,
            at,
            base,
            bytes,
            session_data,
            sha256,
        } => {
            assert_eq!(
                (named.as_str(), *at, base.as_deref()),
                (ticket, 0, Some("r1"))
            );
            assert_eq!(bytes, &expected.bytes);
            assert_eq!(session_data, &expected.session_data);
            assert_eq!(sha256, &hex(&expected.sha256));
        }
        _ => unreachable!(),
    }

    let verify = json!({"type":"checkpoint_ticket","ticket":"00000000-0000-0000-0000-0000000000a2","purpose":"verify","at":0,"base":"r1","major":null});
    let out = seat.handle(LivePageMsg::Frame(verify.to_string()), 30);
    let hash = out
        .iter()
        .find(|message| matches!(message, LiveEditorMsg::Hash { .. }))
        .expect("a verify ticket posts the hash");
    assert!(
        matches!(hash, LiveEditorMsg::Hash { at: 0, sha256, session_sha256, .. } if *sha256 == hex(&expected.sha256) && *session_sha256 == hex(&expected.session_sha256))
    );
    assert!(
        !out.iter()
            .any(|message| matches!(message, LiveEditorMsg::Checkpoint { .. })),
        "a verify ticket posts only the hash"
    );

    let wrong = json!({"type":"checkpoint_ticket","ticket":"00000000-0000-0000-0000-0000000000a3","purpose":"write","at":9,"base":"r1","major":null});
    let out = seat.handle(LivePageMsg::Frame(wrong.to_string()), 40);
    assert!(
        !out.iter().any(|message| matches!(
            message,
            LiveEditorMsg::Checkpoint { .. } | LiveEditorMsg::Hash { .. }
        )),
        "a failure posts nothing"
    );
    assert!(
        sends(&out)
            .iter()
            .any(|frame| frame["type"] == "checkpoint_failed"
                && frame["ticket"] == "00000000-0000-0000-0000-0000000000a3")
    );
}

#[test]
fn the_adapter_hears_its_place_and_each_checkpoint_position() {
    let entry = alices_entry(10);
    let (mut seat, _) = opened("b", Arc::default(), 10);
    join_live(&mut seat, 3, 10);
    assert_eq!(
        seat.adapter().placed,
        Some(3),
        "the editor is told its participant number once it has one"
    );
    seat.handle(LivePageMsg::Frame(entry), 20);
    assert_eq!(lines(&seat), vec!["41".to_string()]);
    let write = json!({"type":"checkpoint_ticket","ticket":"00000000-0000-0000-0000-0000000000b1","purpose":"write","at":1,"base":"r1","major":null});
    let out = seat.handle(LivePageMsg::Frame(write.to_string()), 30);
    assert!(
        out.iter()
            .any(|message| matches!(message, LiveEditorMsg::Checkpoint { at: 1, .. }))
    );
    assert_eq!(
        seat.adapter().checkpoint_at.get(),
        Some(1),
        "the checkpoint is written for the ticket's position"
    );
}

#[test]
fn client_error_asks_the_page_to_reconnect() {
    let (mut seat, _) = opened("a", Arc::default(), 10);
    let out = seat.handle(
        LivePageMsg::Frame(r#"{"type":"sentinel-secret-7"}"#.into()),
        20,
    );
    assert!(
        out.iter()
            .any(|message| matches!(message, LiveEditorMsg::Reset { kind: "malformed" })),
        "{out:?}"
    );
    let shown = format!("{out:?}");
    assert!(
        !shown.contains("sentinel"),
        "a reset carries the kind only: {shown}"
    );
    let fields = out
        .iter()
        .map(LiveEditorMsg::fields)
        .map(|fields| fields.to_string())
        .collect::<String>();
    assert!(
        !fields.contains("sentinel"),
        "nothing from the frame reaches the page: {fields}"
    );
}

#[test]
fn ticks_without_drawing_send_heartbeats() {
    let (mut seat, _) = opened("a", Arc::default(), 10);
    join_live(&mut seat, 3, 10);
    let out = seat.handle(LivePageMsg::Tick, 10 + 60_000 + 10);
    assert!(
        sends(&out).iter().any(|frame| frame["type"] == "heartbeat"),
        "a tick alone sends the heartbeat: {out:?}"
    );
}

#[test]
fn frames_apply_without_drawing() {
    let entry = alices_entry(10);
    let (mut bob, _) = opened("bob", Arc::default(), 10);
    join_live(&mut bob, 3, 10);
    bob.handle(LivePageMsg::Frame(entry), 50);
    assert_eq!(
        lines(&bob),
        ["41"],
        "the frame is applied in the handler, with no frame drawn"
    );
}

#[test]
fn crash_note_round_trips() {
    let key = crash_note_key("pdfcraft", DOCUMENT);
    assert_eq!(key, "pdfcraft-live-applying:doc-1");
    let entry = alices_entry(10);
    let notes = Arc::new(MemoryNotes::default());
    let (mut bob, _) = opened("bob", notes.clone(), 10);
    join_live(&mut bob, 3, 10);
    notes.writes.lock().unwrap().clear();
    bob.handle(LivePageMsg::Frame(entry), 50);
    let writes = notes.writes.lock().unwrap().clone();
    assert_eq!(
        writes,
        vec![(key.clone(), Some("1".to_string())), (key.clone(), None)],
        "noted before applying, cleared after"
    );

    let left = Arc::new(MemoryNotes::default());
    left.notes.lock().unwrap().insert(key.clone(), "7".into());
    let (reloaded, _) = opened("bob", left, 60);
    assert_eq!(
        reloaded.crashed_at(),
        Some(7),
        "a note found at start becomes the crash position"
    );

    let garbled = Arc::new(MemoryNotes::default());
    garbled.notes.lock().unwrap().insert(key, "seven".into());
    let (fresh, _) = opened("bob", garbled, 70);
    assert_eq!(
        fresh.crashed_at(),
        None,
        "a note that is not a position is ignored"
    );
}

#[test]
fn every_tick_is_answered_with_state() {
    let mut idle = LiveSeat::new(Lines::new("a"), Arc::new(MemoryNotes::default()));
    let out = idle.handle(LivePageMsg::Tick, 1);
    assert!(
        matches!(
            out.as_slice(),
            [LiveEditorMsg::State {
                phase: "idle",
                waiting: 0,
                can_edit: false
            }]
        ),
        "{out:?}"
    );
    assert!(!idle.is_active());

    let (mut seat, _) = opened("a", Arc::default(), 10);
    join_live(&mut seat, 3, 10);
    assert!(seat.is_active());
    for now in [100, 200, 300] {
        let out = seat.handle(LivePageMsg::Tick, now);
        let states = out
            .iter()
            .filter(|message| {
                matches!(
                    message,
                    LiveEditorMsg::State {
                        phase: "live",
                        waiting: 0,
                        can_edit: true
                    }
                )
            })
            .count();
        assert_eq!(states, 1, "each tick gets one state: {out:?}");
    }
}

#[test]
fn checkpoint_and_empty_bases_load_in_the_seat() {
    let (mut bob, _) = opened("bob", Arc::default(), 10);
    awaiting_base(&mut bob, 3, Some("r2"), 20);
    let stray = PageBase {
        revision: Some("r2".into()),
        at: 5,
        bytes: b"x".to_vec(),
        session_data: None,
        stamp: None,
    };
    bob.handle(LivePageMsg::Base(stray), 25);
    assert_eq!(
        phase(&mut bob, 26),
        "loading_base",
        "a base that was not asked for is ignored"
    );
    let base = PageBase {
        revision: Some("r2".into()),
        at: 0,
        bytes: b"x".to_vec(),
        session_data: Some(b"ids".to_vec()),
        stamp: Some((1_795_219_200_000, 7)),
    };
    bob.handle(LivePageMsg::Base(base), 30);
    assert_eq!(
        phase(&mut bob, 31),
        "live",
        "a checkpoint base loads with its stamp"
    );

    let (mut carol, _) = opened("carol", Arc::default(), 10);
    awaiting_base(&mut carol, 4, None, 20);
    let stray_bytes = PageBase {
        revision: None,
        at: 0,
        bytes: b"not empty".to_vec(),
        session_data: None,
        stamp: None,
    };
    carol.handle(LivePageMsg::Base(stray_bytes), 30);
    assert_eq!(
        phase(&mut carol, 31),
        "live",
        "no revision is the empty document, whatever bytes come with it"
    );

    let (mut dave, _) = opened("dave", Arc::default(), 10);
    awaiting_base(&mut dave, 5, Some("r1"), 20);
    let broken = PageBase {
        revision: Some("r1".into()),
        at: 0,
        bytes: b"not a document".to_vec(),
        session_data: None,
        stamp: None,
    };
    let out = dave.handle(LivePageMsg::Base(broken), 30);
    assert!(
        out.iter()
            .any(|message| matches!(message, LiveEditorMsg::Reset { kind: "base" })),
        "{out:?}"
    );
}

#[test]
fn access_change_posts_a_read_only_notice() {
    let (mut seat, _) = opened("a", Arc::default(), 10);
    join_live(&mut seat, 3, 10);
    let out = seat.handle(
        LivePageMsg::Frame(json!({"type":"access","can_edit":false}).to_string()),
        20,
    );
    assert_eq!(
        notices(&out),
        vec![json!({"kind":"read_only","read_only":true})],
        "{out:?}"
    );
}

#[test]
fn engine_mismatch_stops_the_seat() {
    let (mut seat, _) = opened("a", Arc::default(), 10);
    let frame = json!({"type":"engine_mismatch","room_engine":"abc123"}).to_string();
    let mut out = seat.handle(LivePageMsg::Frame(frame), 20);
    assert_eq!(
        notices(&out),
        vec![json!({"kind":"engine_mismatch"})],
        "{out:?}"
    );
    assert!(
        out.iter().any(|message| matches!(
            message,
            LiveEditorMsg::State {
                phase: "closed",
                ..
            }
        )),
        "{out:?}"
    );
    out.extend(seat.handle(LivePageMsg::Closed, 30));
    out.extend(seat.handle(LivePageMsg::Open, 40));
    out.extend(seat.handle(LivePageMsg::Tick, 100_000));
    assert!(sends(&out).is_empty(), "no new join: {out:?}");
    assert!(
        !out.iter()
            .any(|message| matches!(message, LiveEditorMsg::Reset { .. })),
        "no reconnect request: {out:?}"
    );
}

#[test]
fn a_tab_the_page_may_not_edit_is_refused() {
    let mut seat = LiveSeat::new(Lines::new("a"), Arc::new(MemoryNotes::default()));
    seat.handle(start_msg(false), 10);
    seat.handle(LivePageMsg::Open, 11);
    join_live(&mut seat, 3, 12);
    let refused = add_line(&mut seat, "9", 20).unwrap_err();
    assert!(
        matches!(
            refused.error,
            SeatError::Local(collab_live::client::LocalError::ReadOnly)
        ),
        "{:?}",
        refused.error
    );
    assert!(lines(&seat).is_empty(), "nothing was shown");
    assert!(!seat.page_may_edit() && !seat.may_edit());

    let (mut editor, _) = opened("b", Arc::default(), 10);
    join_live(&mut editor, 4, 10);
    let sent = add_line(&mut editor, "9", 20).unwrap();
    assert!(
        sends(&sent).iter().any(|frame| frame["type"] == "entry"),
        "an editing tab sends the change"
    );
    assert_eq!(lines(&editor), ["9"]);
    assert!(editor.page_may_edit() && editor.may_edit());
}

#[test]
fn a_change_the_editor_cannot_prepare_is_refused_with_the_flush() {
    let (mut seat, _) = opened("a", Arc::default(), 10);
    join_live(&mut seat, 3, 10);
    for n in 0..=MAX_ENTRIES_PER_WINDOW {
        add_line(&mut seat, &n.to_string(), 100).unwrap();
    }
    let refused = seat
        .submit(1_200, |_, _| Err("nothing to undo".into()))
        .unwrap_err();
    assert!(matches!(refused.error, SeatError::Editor(_)));
    assert!(
        sends(&refused.out)
            .iter()
            .any(|frame| frame["type"] == "entry"),
        "the held change goes out with the refusal: {:?}",
        refused.out
    );
}

#[test]
fn messages_wait_while_the_app_holds_the_seat() {
    let core = LiveCore::new(LiveSeat::new(
        Lines::new("a"),
        Arc::new(MemoryNotes::default()),
    ));
    let held = core.seat().borrow_mut();
    assert!(
        core.hear(start_msg(true), 10).is_empty(),
        "the seat is busy: the start waits"
    );
    assert!(core.hear(LivePageMsg::Open, 11).is_empty());
    assert!(!core.active().get(), "nothing has run yet");
    drop(held);
    let out = core.drain(12);
    assert!(
        sends(&out).iter().any(|frame| frame["type"] == "live_join"),
        "start, then open, in order: {out:?}"
    );
    assert!(
        core.active().get(),
        "the live flag turns on as the start is handled"
    );
    let out = core.hear(LivePageMsg::Stop, 13);
    assert!(sends(&out).iter().any(|frame| frame["type"] == "leave"));
    assert!(
        !core.active().get(),
        "and off in the same handler as the stop"
    );
}

#[test]
fn the_queue_is_bounded_by_bytes_and_overflow_resets() {
    let mut queue = PageQueue::default();
    let frame = || LivePageMsg::Frame("x".repeat(MAX_FRAME_BYTES));
    let mut pushed = 0;
    while queue.push(frame()).is_ok() {
        pushed += 1;
        assert!(
            pushed <= MAX_QUEUED_BYTES / MAX_FRAME_BYTES,
            "frames are bounded by their bytes"
        );
    }
    assert_eq!(
        queue.len(),
        0,
        "an overflow sheds what a reconnect sends again"
    );
    assert!(
        queue.push(LivePageMsg::Closed).is_ok(),
        "the socket closes after the reset"
    );
    assert!(matches!(queue.pop(), Some(LivePageMsg::Closed)));
    let base = || {
        LivePageMsg::Base(PageBase {
            revision: None,
            at: 0,
            bytes: vec![0; 16],
            session_data: None,
            stamp: None,
        })
    };
    assert!(queue.push(base()).is_ok());
    assert!(
        queue.push(base()).is_err(),
        "a second base while one waits is an overflow, not a silent drop"
    );
    assert!(queue.push(LivePageMsg::Stop).is_ok());
    assert_eq!(queue.len(), 1);
    assert!(
        matches!(queue.pop(), Some(LivePageMsg::Stop)),
        "a stop is never shed"
    );

    let core = LiveCore::new(LiveSeat::new(
        Lines::new("a"),
        Arc::new(MemoryNotes::default()),
    ));
    let held = core.seat().borrow_mut();
    let mut out = Vec::new();
    for _ in 0..=(MAX_QUEUED_BYTES / MAX_FRAME_BYTES) {
        out.extend(core.hear(frame(), 10));
    }
    drop(held);
    assert!(
        out.iter()
            .any(|message| matches!(message, LiveEditorMsg::Reset { kind: "overloaded" })),
        "the page is told: {out:?}"
    );
}

#[test]
fn lifecycle_messages_are_bounded_and_one_reset_per_overflow() {
    let mut queue = PageQueue::default();
    while queue
        .push(LivePageMsg::Frame("x".repeat(MAX_FRAME_BYTES)))
        .is_ok()
    {}
    for _ in 0..10_000 {
        let _ = queue.push(LivePageMsg::Open);
        let _ = queue.push(LivePageMsg::Closed);
    }
    assert!(
        queue.len() <= 4,
        "only the last of each lifecycle message is kept: {}",
        queue.len()
    );

    let core = LiveCore::new(LiveSeat::new(
        Lines::new("a"),
        Arc::new(MemoryNotes::default()),
    ));
    let held = core.seat().borrow_mut();
    let mut resets = 0;
    for _ in 0..40 {
        resets += core
            .hear(LivePageMsg::Frame("x".repeat(MAX_FRAME_BYTES)), 10)
            .iter()
            .filter(|m| matches!(m, LiveEditorMsg::Reset { .. }))
            .count();
    }
    assert_eq!(
        resets, 1,
        "frames after an overflow are dropped quietly until the socket closes"
    );
    core.hear(LivePageMsg::Closed, 11);
    drop(held);
}

#[test]
fn an_overflow_ends_with_any_lifecycle_message() {
    for end in [LivePageMsg::Open, LivePageMsg::Stop, start_msg(true)] {
        let mut queue = PageQueue::default();
        while queue.push(LivePageMsg::Frame("x".repeat(1 << 20))).is_ok() {}
        assert!(
            queue.push(LivePageMsg::Tick).is_ok() && queue.is_empty(),
            "dropped quietly while overflowed"
        );
        queue.push(end).unwrap();
        let before = queue.len();
        queue.push(LivePageMsg::Tick).unwrap();
        assert_eq!(
            queue.len(),
            before + 1,
            "heard again after the next lifecycle message"
        );
    }
}

#[test]
fn the_seat_is_offline_while_the_connection_is_down() {
    let core = LiveCore::new(LiveSeat::new(
        Lines::new("a"),
        Arc::new(MemoryNotes::default()),
    ));
    core.hear(start_msg(true), 10);
    core.hear(LivePageMsg::Open, 11);
    assert!(core.seat().borrow().offline(), "not yet live (joining)");
    join_live(&mut core.seat().borrow_mut(), 3, 12);
    assert!(!core.seat().borrow().offline(), "live");
    core.hear(LivePageMsg::Closed, 13);
    assert!(core.seat().borrow().offline(), "the connection dropped");
}

#[test]
fn the_shared_session_is_lent_for_each_frame() {
    let core = LiveCore::new(LiveSeat::new(
        Lines::new("a"),
        Arc::new(MemoryNotes::default()),
    ));
    core.hear(start_msg(true), 10);
    core.hear(LivePageMsg::Open, 11);
    join_live(&mut core.seat().borrow_mut(), 3, 12);
    let mut shown = StandIn::new("screen");
    core.lend(&mut shown);
    assert!(core.is_lent());
    assert!(
        core.hear(LivePageMsg::Tick, 20).is_empty(),
        "while it is lent, page messages wait"
    );
    core.give_back(&mut shown);
    assert!(
        core.drain(21)
            .iter()
            .any(|message| matches!(message, LiveEditorMsg::State { .. })),
        "the waiting tick is answered"
    );

    // The screen's own change moves the shown session into the seat and back.
    core.lend(&mut shown);
    let out = core
        .seat()
        .borrow_mut()
        .with_session(&mut shown, |seat| add_line(seat, "7", 30))
        .unwrap();
    assert!(sends(&out).iter().any(|frame| frame["type"] == "entry"));
    assert_eq!(shown.lines(), ["7"], "shown at once");
    core.give_back(&mut shown);

    core.hear(LivePageMsg::Stop, 40);
    let mut after = StandIn::new("screen");
    core.lend(&mut after);
    assert!(!core.is_lent(), "nothing is shared any more");
    assert_eq!(after.lines(), ["7"], "the app shows the document, unshared");
}

#[test]
fn a_hidden_tab_keeps_applying_frames_and_answering_ticks() {
    let entry = alices_entry(10);
    let core = LiveCore::new(LiveSeat::new(
        Lines::new("bob"),
        Arc::new(MemoryNotes::default()),
    ));
    core.hear(start_msg(true), 10);
    core.hear(LivePageMsg::Open, 11);
    join_live(&mut core.seat().borrow_mut(), 3, 12);
    let mut shown = StandIn::new("screen");
    for _ in 0..3 {
        let (_, seen) = core.during(&mut shown, 20, |session| session.lines().len());
        assert_eq!(seen, 0);
    }
    assert!(!core.is_lent(), "nothing stays lent after a call");
    let out = core.hear(LivePageMsg::Tick, 60_100);
    assert!(
        out.iter()
            .any(|message| matches!(message, LiveEditorMsg::State { phase: "live", .. })),
        "the tick is answered: {out:?}"
    );
    assert!(
        sends(&out).iter().any(|frame| frame["type"] == "heartbeat"),
        "and the heartbeat goes"
    );
    core.hear(LivePageMsg::Frame(entry), 60_200);
    let (_, seen) = core.during(&mut shown, 60_300, |session| session.lines());
    assert_eq!(seen, ["41"], "the frame was applied while hidden");
}

#[test]
fn others_come_from_the_page_names_and_presence_notes() {
    let (mut bob, _) = opened("bob", Arc::default(), 10);
    join_live(&mut bob, 3, 10);
    let people = vec![PagePerson {
        participant: 2,
        name: "Ann".into(),
        initials: "A".into(),
        colour: "#336699".into(),
        connected: true,
    }];
    bob.handle(LivePageMsg::People(people), 60);
    assert!(bob.others().is_empty(), "no place without a presence note");
    bob.handle(
        LivePageMsg::Frame(
            json!({"type":"presence","participant":2,"payload":"page 3"}).to_string(),
        ),
        65,
    );
    let others = bob.others();
    assert_eq!(others.len(), 1);
    assert_eq!(
        (
            others[0].person.participant,
            others[0].note.as_str(),
            others[0].can_edit
        ),
        (2, "page 3", true)
    );
    bob.handle(
        LivePageMsg::Frame(json!({"type":"presence","participant":2,"payload":null}).to_string()),
        66,
    );
    assert!(bob.others().is_empty(), "a cleared note removes the place");
    bob.handle(
        LivePageMsg::Frame(
            json!({"type":"presence","participant":2,"payload":"page 4"}).to_string(),
        ),
        67,
    );
    let room = json!({"type":"people","people":[{"participant":2,"client":"00000000-0000-0000-0000-000000000002","user":"00000000-0000-0000-0000-000000000009","name":"Ann","can_edit":false,"connected":false}]});
    bob.handle(LivePageMsg::Frame(room.to_string()), 70);
    assert!(
        bob.others().is_empty(),
        "a dropped connection takes the place away at once"
    );
}

#[test]
fn a_flood_of_presence_notes_for_unknown_participants_is_bounded() {
    let (mut bob, _) = opened("bob", Arc::default(), 10);
    join_live(&mut bob, 3, 10);
    for participant in 100..(100 + 3 * MAX_PEOPLE as u32) {
        let frame = json!({"type":"presence","participant":participant,"payload":"n"});
        bob.handle(LivePageMsg::Frame(frame.to_string()), 70);
    }
    assert!(
        bob.presence_count() <= MAX_PEOPLE,
        "the map holds {} notes",
        bob.presence_count()
    );
}

#[test]
fn a_tick_sends_the_presence_note_and_an_oversized_one_pushes_nothing() {
    let (mut alice, _) = opened("alice", Arc::default(), 10);
    join_live(&mut alice, 2, 10);
    alice.adapter_mut().note = Some("page 1".into());
    let out = alice.handle(LivePageMsg::Tick, 60_000);
    let sent = sends(&out);
    assert!(
        sent.iter()
            .any(|frame| frame["type"] == "presence" && frame["payload"] == "page 1"),
        "the tick pushes a presence frame: {out:?}"
    );
    let out = alice.handle(LivePageMsg::Tick, 60_500);
    assert!(
        !sends(&out).iter().any(|frame| frame["type"] == "presence"),
        "an unchanged note is not sent again"
    );
    alice.adapter_mut().note = Some("y".repeat(2_000));
    let out = alice.handle(LivePageMsg::Tick, 61_000);
    assert!(
        !sends(&out).iter().any(|frame| frame["type"] == "presence"),
        "an oversized note sends nothing"
    );
}

#[test]
fn an_over_limit_room_asks_the_page_to_wait_and_rejoin() {
    let (mut seat, _) = opened("a", Arc::default(), 10);
    join_live(&mut seat, 3, 10);
    let out = seat.handle(
        LivePageMsg::Frame(json!({"type":"unavailable","reason":"log_over_limit"}).to_string()),
        20,
    );
    assert!(
        out.iter().any(|message| matches!(
            message,
            LiveEditorMsg::Reset {
                kind: "unavailable"
            }
        )),
        "{out:?}"
    );
    assert!(seat.is_active(), "the session is kept");
    let out = seat.handle(LivePageMsg::Open, 30);
    assert!(
        sends(&out).iter().any(|frame| frame["type"] == "live_join"),
        "the same client joins again"
    );
}

#[test]
fn a_replaced_base_at_the_same_position_is_loaded() {
    let (mut seat, _) = opened("a", Arc::default(), 10);
    join_live(&mut seat, 3, 10);
    seat.handle(LivePageMsg::Closed, 20);
    seat.handle(LivePageMsg::Open, 21);
    seat.handle(LivePageMsg::Frame(joined(3, "kept")), 22);
    let out = seat.handle(
        LivePageMsg::Frame(
            json!({"type":"catchup","base":0,"revision":"r-outside","from":0,"head":0}).to_string(),
        ),
        23,
    );
    assert!(out.iter().any(|message| matches!(message, LiveEditorMsg::Load { revision: Some(r), at: 0 } if r == "r-outside")), "{out:?}");
}

#[test]
fn a_refused_change_posts_a_notice() {
    let (mut seat, _) = opened("a", Arc::default(), 10);
    join_live(&mut seat, 3, 10);
    add_line(&mut seat, "x", 20).unwrap();
    let out = seat.handle(
        LivePageMsg::Frame(json!({"type":"refused","local":1,"reason":"rate_limited"}).to_string()),
        30,
    );
    assert_eq!(
        notices(&out),
        vec![json!({"kind":"change_refused","reason":"rate_limited"})],
        "{out:?}"
    );
    assert!(lines(&seat).is_empty(), "the refused change is taken back");
}
