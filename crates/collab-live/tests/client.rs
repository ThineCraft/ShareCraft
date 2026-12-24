//! The live client's agreed and shown states: showing, confirming, refusing, going back and
//! re-running, with the stand-in document and hand-written server frames.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use collab_core::ids::{ClientId, Seq};
use collab_live::client::{
    AgreedSnapshot, ClientError, Crash, Effect, EntryView, Event, LiveClient, LiveConfig,
    LiveEditor, LocalError, Mode, Outcome, Phase, Step,
};
use collab_live::ids::LiveId;
use collab_live::stand_in::{StandIn, StandInOp};
use protocol::live::{
    LiveBuild, LocalNo, MajorReason, ParticipantNo, RefusedReason, TicketPurpose,
};
use serde_json::{Value, json};
use uuid::Uuid;

const FORMAT: &str = "stand-in/1";

/// Another person's client.
fn other(n: u128) -> ClientId {
    serde_json::from_value(json!(format!("00000000-0000-0000-0000-{n:012x}"))).unwrap()
}

fn joined(participant: u32) -> String {
    json!({
        "type": "live_joined",
        "session": "00000000-0000-0000-0000-0000000000aa",
        "participant": participant,
        "place": { "is": "new" },
        "can_edit": true,
        "heartbeat_ms": 60_000,
        "people": [],
    })
    .to_string()
}

fn empty_catchup() -> String {
    json!({ "type": "catchup", "base": 0, "revision": null, "from": 0, "head": 0 }).to_string()
}

/// A change entry from the server.
#[allow(clippy::too_many_arguments)]
fn entry_full(
    seq: u64,
    participant: u32,
    client: ClientId,
    local: u64,
    seen: u64,
    payload: &str,
    at_ms: i64,
    seed: u32,
) -> String {
    json!({
        "type": "entry",
        "entry": {
            "seq": seq,
            "at_ms": at_ms,
            "seed": seed,
            "kind": "change",
            "participant": participant,
            "client": client,
            "local": local,
            "seen": seen,
            "payload": payload,
            "cancelled": false,
        }
    })
    .to_string()
}

fn entry(
    seq: u64,
    participant: u32,
    client: ClientId,
    local: u64,
    seen: u64,
    payload: &str,
) -> String {
    entry_full(
        seq,
        participant,
        client,
        local,
        seen,
        payload,
        1_000 + seq as i64,
        7,
    )
}

fn insert(id: LiveId, text: &str) -> String {
    StandIn::op(&StandInOp::Insert {
        before: None,
        id,
        text: text.to_owned(),
    })
}

fn set(id: LiveId, text: &str) -> String {
    StandIn::op(&StandInOp::Set {
        id,
        text: text.to_owned(),
    })
}

fn config() -> LiveConfig {
    LiveConfig {
        format: FORMAT.to_owned(),
        crashed_at: None,
    }
}

fn checkpoint_client<E: LiveEditor>() -> LiveClient<E> {
    LiveClient::new(config()).with_live_capabilities(true, LiveBuild::Browser)
}

/// A new client at `participant`, driven into `Live` on an empty document.
fn live<E: LiveEditor>(editor: &mut E, participant: u32) -> LiveClient<E> {
    start_live(editor, participant, LiveClient::new(config()))
}

fn checkpoint_live<E: LiveEditor>(editor: &mut E, participant: u32) -> LiveClient<E> {
    start_live(editor, participant, checkpoint_client())
}

fn start_live<E: LiveEditor>(
    editor: &mut E,
    participant: u32,
    mut live: LiveClient<E>,
) -> LiveClient<E> {
    let join = live.connected(0);
    assert_eq!(join.len(), 1);
    live.receive(editor, &joined(participant), 0).unwrap();
    live.receive(editor, &empty_catchup(), 0).unwrap();
    if live.phase() == Phase::LoadingBase {
        live.base_ready(editor, 0).unwrap();
    }
    assert_eq!(live.phase(), Phase::Live);
    live
}

fn checkpoint_ticket(ticket: Uuid, purpose: TicketPurpose, at: u64) -> String {
    json!({
        "type": "checkpoint_ticket",
        "ticket": ticket,
        "purpose": purpose,
        "at": at,
        "base": "base-revision",
        "major": "returning_client_before",
    })
    .to_string()
}

fn sent(step_send: &[String]) -> Vec<Value> {
    step_send
        .iter()
        .map(|frame| serde_json::from_str(frame).unwrap())
        .collect()
}

/// A `StandIn` that counts how often it was sent back to a copy.
struct Counting {
    doc: StandIn,
    restores: usize,
}

impl LiveEditor for Counting {
    type Snapshot = StandIn;

    fn snapshot(&self) -> StandIn {
        self.doc.snapshot()
    }

    fn restore(&mut self, snapshot: &StandIn) {
        self.restores += 1;
        self.doc.restore(snapshot);
    }

    fn apply(&mut self, entry: &EntryView<'_>) -> Result<Outcome, Crash> {
        self.doc.apply(entry)
    }
}

#[test]
fn own_change_is_shown_and_sent() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let id = client.new_ids(1).unwrap();
    let step = client
        .local(&mut doc, insert(id, "a"), Mode::ShowAtOnce, 10)
        .unwrap();
    assert_eq!(doc.lines(), vec!["a"]);
    let frames = sent(&step.send);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "entry");
    assert_eq!(frames[0]["local"], 1);
    assert_eq!(frames[0]["seen"], 0);
    assert_eq!(frames[0]["format"], FORMAT);
    assert_eq!(frames[0]["payload"], insert(id, "a"));
    assert_eq!(client.pending(), 1);
}

#[test]
fn checkpoint_never_covers_a_waiting_change() {
    let mut doc = StandIn::new("a");
    let mut client = checkpoint_client();
    let join: Value = serde_json::from_str(&client.connected(0)[0]).unwrap();
    assert_eq!(join["can_checkpoint"], true);
    assert_eq!(join["build"], "browser");
    client.receive(&mut doc, &joined(1), 0).unwrap();
    client.receive(&mut doc, &empty_catchup(), 0).unwrap();
    client.base_ready(&mut doc, 0).unwrap();

    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "waiting"), Mode::ShowAtOnce, 10)
        .unwrap();
    assert_eq!(doc.lines(), vec!["waiting"]);

    let ticket = Uuid::from_u128(3);
    let step = client
        .receive(
            &mut doc,
            &checkpoint_ticket(ticket, TicketPurpose::Write, 0),
            20,
        )
        .unwrap();
    assert_eq!(
        step.events,
        vec![Event::CheckpointRequested {
            ticket,
            at: Seq(0),
            base: Some("base-revision".to_owned()),
            major: Some(MajorReason::ReturningClientBefore),
        }]
    );

    match client.agreed_snapshot(&doc, Seq(0)).unwrap() {
        AgreedSnapshot::Saved(snapshot) => assert!(snapshot.lines().is_empty()),
        AgreedSnapshot::Editor(_) => panic!("waiting work must require the saved agreed state"),
    }
    assert_eq!(doc.lines(), vec!["waiting"]);
    assert_eq!(
        client.checkpoint_ready(ticket, Seq(0)).unwrap(),
        r#"{"type":"checkpoint_ready","ticket":"00000000-0000-0000-0000-000000000003","at":0}"#
    );
}

#[test]
fn non_checkpoint_client_fingerprints_saved_agreed_state_not_shown_state() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let waiting = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(waiting, "waiting"), Mode::ShowAtOnce, 10)
        .unwrap();

    assert_eq!(doc.lines(), vec!["waiting"]);
    match client.agreed_snapshot(&doc, Seq(0)).unwrap() {
        AgreedSnapshot::Saved(snapshot) => assert!(snapshot.lines().is_empty()),
        AgreedSnapshot::Editor(_) => panic!("optimistic work must use the saved agreed state"),
    }
    assert_eq!(
        client.fingerprint(Seq(0), [0; 32]).unwrap(),
        format!(
            "{{\"type\":\"fingerprint\",\"at\":0,\"entered\":\"{}\"}}",
            "00".repeat(32)
        )
    );
}

#[test]
fn non_checkpoint_client_materializes_each_partially_confirmed_agreed_state() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let confirmed = client.new_ids(1).unwrap();
    let waiting = client.new_ids(1).unwrap();
    let confirmed_payload = insert(confirmed, "confirmed");
    client
        .local(&mut doc, confirmed_payload.clone(), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .local(&mut doc, insert(waiting, "waiting"), Mode::ShowAtOnce, 11)
        .unwrap();
    client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &confirmed_payload),
            20,
        )
        .unwrap();

    assert_eq!(doc.lines(), vec!["confirmed", "waiting"]);
    match client.agreed_snapshot(&doc, Seq(1)).unwrap() {
        AgreedSnapshot::Saved(snapshot) => assert_eq!(snapshot.lines(), vec!["confirmed"]),
        AgreedSnapshot::Editor(_) => panic!("waiting work must not be in the agreed state"),
    }
}

#[test]
fn checkpoint_requires_the_exact_agreed_position() {
    let mut doc = StandIn::new("a");
    let mut client = checkpoint_client();
    client.connected(0);
    client.receive(&mut doc, &joined(1), 0).unwrap();
    client.receive(&mut doc, &empty_catchup(), 0).unwrap();

    assert!(client.agreed_snapshot(&doc, Seq(0)).is_err());
    client.base_ready(&mut doc, 0).unwrap();
    assert!(client.agreed_snapshot(&doc, Seq(1)).is_err());
    assert!(client.checkpoint_ready(Uuid::from_u128(4), Seq(1)).is_err());
}

#[test]
fn checkpoint_includes_confirmed_folded_work_but_not_waiting_work() {
    let mut doc = StandIn::new("a");
    let mut client = checkpoint_live(&mut doc, 1);
    let confirmed = client.new_ids(1).unwrap();
    let waiting = client.new_ids(1).unwrap();
    let confirmed_payload = insert(confirmed, "confirmed");
    client
        .local(&mut doc, confirmed_payload.clone(), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .local(&mut doc, insert(waiting, "waiting"), Mode::ShowAtOnce, 11)
        .unwrap();
    client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &confirmed_payload),
            20,
        )
        .unwrap();

    assert_eq!(doc.lines(), vec!["confirmed", "waiting"]);
    match client.agreed_snapshot(&doc, Seq(1)).unwrap() {
        AgreedSnapshot::Saved(snapshot) => assert_eq!(snapshot.lines(), vec!["confirmed"]),
        AgreedSnapshot::Editor(_) => panic!("waiting work must not be in the agreed state"),
    }
}

#[test]
fn checkpoint_controls_are_host_events() {
    let mut doc = StandIn::new("a");
    let mut client = checkpoint_client();
    client.connected(0);
    client.receive(&mut doc, &joined(1), 0).unwrap();
    client.receive(&mut doc, &empty_catchup(), 0).unwrap();
    client.base_ready(&mut doc, 0).unwrap();

    let verify = Uuid::from_u128(5);
    let step = client
        .receive(
            &mut doc,
            &checkpoint_ticket(verify, TicketPurpose::Verify, 0),
            10,
        )
        .unwrap();
    assert_eq!(
        step.events,
        vec![Event::VerifyRequested {
            ticket: verify,
            at: Seq(0),
            base: Some("base-revision".to_owned()),
        }]
    );

    let paused = json!({ "type": "changes_paused", "entries": 5000, "bytes": 67108864 });
    assert_eq!(
        client
            .receive(&mut doc, &paused.to_string(), 20)
            .unwrap()
            .events,
        vec![Event::ChangesPaused {
            entries: 5_000,
            bytes: 67_108_864,
        }]
    );
    assert_eq!(
        client
            .receive(&mut doc, r#"{"type":"changes_resumed"}"#, 30)
            .unwrap()
            .events,
        vec![Event::ChangesResumed]
    );
}

#[test]
fn fingerprint_requires_an_agreed_position() {
    let mut doc = StandIn::new("a");
    let client = live(&mut doc, 1);
    let entered = [0xab; 32];

    assert!(client.fingerprint(Seq(1), entered).is_err());
    assert_eq!(
        client.fingerprint(Seq(0), entered).unwrap(),
        format!(
            "{{\"type\":\"fingerprint\",\"at\":0,\"entered\":\"{}\"}}",
            "ab".repeat(32)
        )
    );
}

#[test]
fn confirmation_without_others_does_not_go_back() {
    let mut doc = Counting {
        doc: StandIn::new("a"),
        restores: 0,
    };
    let mut client = live(&mut doc, 1);
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "a"), Mode::ShowAtOnce, 10)
        .unwrap();
    let step = client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &insert(id, "a")),
            20,
        )
        .unwrap();
    assert_eq!(doc.restores, 0);
    assert_eq!(client.pending(), 0);
    assert_eq!(client.agreed_seq(), Seq(1));
    assert_eq!(doc.doc.lines(), vec!["a"]);
    assert!(step.events.iter().any(|event| matches!(
        event,
        Event::Applied {
            seq: Seq(1),
            own: true,
            ..
        }
    )));
}

#[test]
fn others_change_rolls_back_and_reruns() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let mine = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(mine, "a"), Mode::ShowAtOnce, 10)
        .unwrap();
    let step = client
        .receive(
            &mut doc,
            &entry(1, 2, other(2), 1, 0, &insert(LiveId(2, 0), "x")),
            20,
        )
        .unwrap();
    assert_eq!(doc.lines(), vec!["x", "a"]);
    assert_eq!(client.agreed_seq(), Seq(1));
    assert_eq!(client.pending(), 1);
    assert!(step.events.iter().any(|event| matches!(
        event,
        Event::Applied {
            seq: Seq(1),
            own: false,
            ..
        }
    )));
}

#[test]
fn racing_changes_converge() {
    // Both start from a line someone else wrote, then change it at the same moment.
    let base = entry(1, 3, other(3), 1, 0, &insert(LiveId(3, 0), "base"));
    let mut doc_a = StandIn::new("a");
    let mut doc_b = StandIn::new("b");
    let mut a = live(&mut doc_a, 1);
    let mut b = live(&mut doc_b, 2);
    a.receive(&mut doc_a, &base, 5).unwrap();
    b.receive(&mut doc_b, &base, 5).unwrap();

    let line = LiveId(3, 0);
    let a_id = a.new_ids(1).unwrap();
    let b_id = b.new_ids(1).unwrap();
    let a_set = set(line, "from a");
    let a_ins = insert(a_id, "a's line");
    let b_set = set(line, "from b");
    let b_ins = insert(b_id, "b's line");
    a.local(&mut doc_a, a_set.clone(), Mode::ShowAtOnce, 10)
        .unwrap();
    a.local(&mut doc_a, a_ins.clone(), Mode::ShowAtOnce, 10)
        .unwrap();
    b.local(&mut doc_b, b_set.clone(), Mode::ShowAtOnce, 10)
        .unwrap();
    b.local(&mut doc_b, b_ins.clone(), Mode::ShowAtOnce, 10)
        .unwrap();

    // The server's order: A's two, then B's two, all made against seen 1.
    let order = [
        entry(2, 1, a.client(), 1, 1, &a_set),
        entry(3, 1, a.client(), 2, 1, &a_ins),
        entry(4, 2, b.client(), 1, 1, &b_set),
        entry(5, 2, b.client(), 2, 1, &b_ins),
    ];
    for frame in &order {
        a.receive(&mut doc_a, frame, 20).unwrap();
        b.receive(&mut doc_b, frame, 20).unwrap();
    }

    let mut fresh = StandIn::new("c");
    for payload in [insert(LiveId(3, 0), "base"), a_set, a_ins, b_set, b_ins] {
        fresh
            .apply(&EntryView {
                seq: None,
                participant: ParticipantNo(1),
                own: false,
                stamp: None,
                payload: &payload,
                rank: None,
                seen: Seq(0),
            })
            .unwrap();
    }
    assert_eq!(doc_a.lines(), doc_b.lines());
    assert_eq!(doc_a.lines(), fresh.lines());
    assert_eq!(doc_a.lines(), vec!["from b", "a's line", "b's line"]);
    assert_eq!(a.pending(), 0);
    assert_eq!(b.pending(), 0);
    assert_eq!(a.agreed_seq(), Seq(5));
    assert_eq!(b.agreed_seq(), Seq(5));
}

#[test]
fn wait_for_server_is_not_shown_until_confirmed() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let id = client.new_ids(1).unwrap();
    let step = client
        .local(&mut doc, insert(id, "a"), Mode::WaitForServer, 10)
        .unwrap();
    assert!(doc.lines().is_empty());
    assert_eq!(sent(&step.send).len(), 1);
    assert_eq!(client.pending(), 1);
    client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &insert(id, "a")),
            20,
        )
        .unwrap();
    assert_eq!(doc.lines(), vec!["a"]);
    assert_eq!(client.pending(), 0);
}

#[test]
fn stamped_change_is_reapplied_with_server_stamp() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "a"), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &insert(id, "a")),
            20,
        )
        .unwrap();
    let stamp = StandIn::op(&StandInOp::Stamp { id });
    client
        .local(&mut doc, stamp.clone(), Mode::ShowAtOnce, 30)
        .unwrap();
    assert_eq!(doc.lines(), vec!["local"]);
    client
        .receive(
            &mut doc,
            &entry_full(2, 1, client.client(), 2, 1, &stamp, 1_763_290_000_000, 42),
            40,
        )
        .unwrap();
    assert_eq!(doc.lines(), vec!["1763290000000/42"]);
    assert_eq!(client.pending(), 0);
}

#[test]
fn each_confirmation_materializes_the_exact_agreed_state() {
    let mut doc = Counting {
        doc: StandIn::new("a"),
        restores: 0,
    };
    let mut client = live(&mut doc, 1);
    let mut payloads = Vec::new();
    for _ in 0..65 {
        let id = client.new_ids(1).unwrap();
        let payload = insert(id, "line");
        client
            .local(&mut doc, payload.clone(), Mode::ShowAtOnce, 10)
            .unwrap();
        payloads.push(payload);
    }
    for (n, payload) in payloads.iter().take(64).enumerate() {
        let seq = n as u64 + 1;
        client
            .receive(
                &mut doc,
                &entry(seq, 1, client.client(), seq, 0, payload),
                20,
            )
            .unwrap();
    }
    assert_eq!(doc.restores, 64);
    assert_eq!(client.pending(), 1);
    assert_eq!(client.agreed_seq(), Seq(64));
    assert_eq!(doc.doc.lines().len(), 65);
}

#[test]
fn refusal_takes_the_change_back() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let first = client.new_ids(1).unwrap();
    let second = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(first, "one"), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .local(&mut doc, insert(second, "two"), Mode::ShowAtOnce, 10)
        .unwrap();
    assert_eq!(doc.lines(), vec!["one", "two"]);
    let refused = json!({ "type": "refused", "local": 1, "reason": "too_large" }).to_string();
    let step = client.receive(&mut doc, &refused, 20).unwrap();
    assert_eq!(doc.lines(), vec!["two"]);
    assert_eq!(client.pending(), 1);
    assert!(step.events.contains(&Event::Refused {
        local: LocalNo(1),
        reason: RefusedReason::TooLarge,
    }));
}

#[test]
fn losing_edit_rights_drops_waiting_changes() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    client
        .receive(
            &mut doc,
            &entry(1, 2, other(2), 1, 0, &insert(LiveId(2, 0), "agreed")),
            5,
        )
        .unwrap();
    for text in ["one", "two"] {
        let id = client.new_ids(1).unwrap();
        client
            .local(&mut doc, insert(id, text), Mode::ShowAtOnce, 10)
            .unwrap();
    }
    assert_eq!(doc.lines(), vec!["agreed", "one", "two"]);
    let access = json!({ "type": "access", "can_edit": false }).to_string();
    let step = client.receive(&mut doc, &access, 20).unwrap();
    assert!(step.events.contains(&Event::DroppedPending { count: 2 }));
    assert!(
        step.events
            .contains(&Event::AccessChanged { can_edit: false })
    );
    assert_eq!(doc.lines(), vec!["agreed"]);
    assert_eq!(client.pending(), 0);
    assert!(!client.can_edit());
    let id = client.new_ids(1).unwrap();
    assert_eq!(
        client
            .local(&mut doc, insert(id, "three"), Mode::ShowAtOnce, 30)
            .unwrap_err(),
        LocalError::ReadOnly
    );
    assert_eq!(doc.lines(), vec!["agreed"]);
}

#[test]
fn out_of_order_entry_is_an_error() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let error = client
        .receive(
            &mut doc,
            &entry(2, 2, other(2), 1, 0, &insert(LiveId(2, 0), "x")),
            5,
        )
        .unwrap_err();
    assert_eq!(
        error,
        ClientError::OutOfOrder {
            expected: Seq(1),
            got: Seq(2),
        }
    );
    assert!(doc.lines().is_empty());
    assert_eq!(client.agreed_seq(), Seq(0));
}

#[test]
fn refusal_out_of_turn_is_desync() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let first = client.new_ids(1).unwrap();
    let second = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(first, "one"), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .local(&mut doc, insert(second, "two"), Mode::ShowAtOnce, 10)
        .unwrap();
    // A refusal for a change that is not first in line is out of step.
    let refused = json!({ "type": "refused", "local": 2, "reason": "rate_limited" }).to_string();
    assert!(matches!(
        client.receive(&mut doc, &refused, 20).unwrap_err(),
        ClientError::Desync(_)
    ));
    assert_eq!(client.pending(), 2);
}

#[test]
fn own_entry_past_the_first_in_line_means_the_earlier_were_refused() {
    // Found by the convergence test: local 1 was refused while the person was briefly a
    // viewer, local 2 was stored, and the connection dropped before either answer arrived.
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let first = client.new_ids(1).unwrap();
    let second = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(first, "one"), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .local(&mut doc, insert(second, "two"), Mode::ShowAtOnce, 10)
        .unwrap();
    let step = client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 2, 0, &insert(second, "two")),
            20,
        )
        .unwrap();
    // The server takes numbers in order, so local 1 will never be stored.
    assert!(step.events.contains(&Event::Refused {
        local: LocalNo(1),
        reason: RefusedReason::Unknown,
    }));
    assert_eq!(doc.lines(), vec!["two"]);
    assert_eq!(client.pending(), 0);
    assert_eq!(client.agreed_seq(), Seq(1));
    // The lost refusal, if it is sent again, is ignored.
    let refused = json!({ "type": "refused", "local": 1, "reason": "read_only" }).to_string();
    assert_eq!(
        client.receive(&mut doc, &refused, 30).unwrap(),
        Default::default()
    );
    // Content that differs from the waiting change is still out of step.
    let third = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(third, "three"), Mode::ShowAtOnce, 40)
        .unwrap();
    assert!(matches!(
        client
            .receive(
                &mut doc,
                &entry(2, 1, client.client(), 3, 1, &insert(third, "other")),
                50,
            )
            .unwrap_err(),
        ClientError::Desync(_)
    ));
    assert_eq!(client.pending(), 1);
}

#[test]
fn oversized_local_change_is_refused() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let error = client
        .local(&mut doc, "x".repeat(262_145), Mode::ShowAtOnce, 10)
        .unwrap_err();
    assert_eq!(error, LocalError::TooLarge);
    assert_eq!(client.pending(), 0);
    let step = client
        .local(&mut doc, "x".repeat(262_144), Mode::ShowAtOnce, 10)
        .unwrap();
    assert_eq!(sent(&step.send).len(), 1);
    assert_eq!(client.pending(), 1);
}

#[test]
fn local_change_before_live_is_refused() {
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    assert_eq!(
        client
            .local(&mut doc, insert(LiveId(1, 0), "a"), Mode::ShowAtOnce, 0)
            .unwrap_err(),
        LocalError::NotLive
    );
    assert!(doc.lines().is_empty());
}

#[test]
fn crashing_local_change_is_taken_back() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "kept"), Mode::ShowAtOnce, 10)
        .unwrap();
    let crash = StandIn::op(&StandInOp::CrashIf {
        device: "a".to_owned(),
    });
    let error = client
        .local(&mut doc, crash, Mode::ShowAtOnce, 20)
        .unwrap_err();
    assert_eq!(error, LocalError::Crashed);
    assert_eq!(doc.lines(), vec!["kept"]);
    assert_eq!(client.pending(), 1);
}

#[test]
fn malformed_frame_is_an_error() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    assert!(matches!(
        client.receive(&mut doc, "not json", 5).unwrap_err(),
        ClientError::Malformed { .. }
    ));
}

/// The server's answer to a join that kept the place `participant`.
fn joined_kept(participant: u32) -> String {
    let mut frame: Value = serde_json::from_str(&joined(participant)).unwrap();
    frame["place"] = json!({ "is": "kept" });
    frame.to_string()
}

fn catchup(base: u64, from: u64, head: u64) -> String {
    json!({ "type": "catchup", "base": base, "revision": null, "from": from, "head": head })
        .to_string()
}

#[test]
fn refusal_after_access_loss_is_ignored() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    for text in ["one", "two"] {
        let id = client.new_ids(1).unwrap();
        client
            .local(&mut doc, insert(id, text), Mode::ShowAtOnce, 10)
            .unwrap();
    }
    let access = json!({ "type": "access", "can_edit": false }).to_string();
    client.receive(&mut doc, &access, 20).unwrap();
    // The server refused both before it saw the role change reach the client.
    for local in [1, 2] {
        let refused =
            json!({ "type": "refused", "local": local, "reason": "read_only" }).to_string();
        let step = client.receive(&mut doc, &refused, 30).unwrap();
        assert_eq!(step, Default::default());
    }
    assert_eq!(client.phase(), Phase::Live);
    assert!(doc.lines().is_empty());
    // A refusal of a number this client never gave out is still out of step.
    let never = json!({ "type": "refused", "local": 3, "reason": "read_only" }).to_string();
    assert!(matches!(
        client.receive(&mut doc, &never, 40).unwrap_err(),
        ClientError::Desync(_)
    ));
}

#[test]
fn fresh_clients_get_different_ids() {
    let first: LiveClient<StandIn> = LiveClient::new(config());
    let second: LiveClient<StandIn> = LiveClient::new(config());
    assert_ne!(first.client(), second.client());
    assert_eq!(first.resume(), None);
    // The join frame names the client's own identifier and no place.
    let mut third: LiveClient<StandIn> = LiveClient::new(config());
    let join: Value = serde_json::from_str(&third.connected(0)[0]).unwrap();
    assert_eq!(join["client"], json!(third.client()));
    assert_eq!(join["resume"], Value::Null);
    assert_eq!(join["seen"], Value::Null);
}

#[test]
fn reconnect_keeps_local_numbers_and_ids() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let first = client.new_ids(1).unwrap();
    assert_eq!(first, LiveId(1, 0));
    client
        .local(&mut doc, insert(first, "one"), Mode::ShowAtOnce, 10)
        .unwrap();

    client.disconnected(20);
    let join: Value = serde_json::from_str(&client.connected(30)[0]).unwrap();
    assert_eq!(join["client"], json!(client.client()));
    assert_eq!(join["resume"]["participant"], 1);
    assert_eq!(join["seen"], 0);
    client.receive(&mut doc, &joined_kept(1), 40).unwrap();
    let step = client.receive(&mut doc, &catchup(0, 0, 0), 40).unwrap();
    assert_eq!(client.phase(), Phase::Live);
    // The unconfirmed change goes again under its own number.
    let resent = sent(&step.send);
    assert_eq!(resent.len(), 1);
    assert_eq!(resent[0]["local"], 1);

    // New work carries on from where the client was.
    let second = client.new_ids(1).unwrap();
    assert_eq!(second, LiveId(1, 1));
    let step = client
        .local(&mut doc, insert(second, "two"), Mode::ShowAtOnce, 50)
        .unwrap();
    assert_eq!(sent(&step.send)[0]["local"], 2);
    assert_eq!(doc.lines(), vec!["one", "two"]);
}

#[test]
fn own_confirmation_with_other_content_is_desync() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "mine"), Mode::ShowAtOnce, 10)
        .unwrap();
    let error = client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &insert(id, "not mine")),
            20,
        )
        .unwrap_err();
    assert!(matches!(error, ClientError::Desync(_)));
    assert_eq!(client.pending(), 1);
}

#[test]
fn others_entry_lands_after_materialized_own_entries() {
    let mut doc = Counting {
        doc: StandIn::new("a"),
        restores: 0,
    };
    let mut client = live(&mut doc, 1);
    let a = client.new_ids(1).unwrap();
    let b = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(a, "a"), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .local(&mut doc, insert(b, "b"), Mode::ShowAtOnce, 10)
        .unwrap();
    // "a" is confirmed into the exact agreed copy; "b" still waits.
    client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &insert(a, "a")),
            20,
        )
        .unwrap();
    assert_eq!(doc.restores, 1);
    client
        .receive(
            &mut doc,
            &entry(2, 2, other(2), 1, 0, &insert(LiveId(2, 0), "x")),
            30,
        )
        .unwrap();
    assert_eq!(doc.doc.lines(), vec!["a", "x", "b"]);
    assert_eq!(doc.restores, 2);
    assert_eq!(client.agreed_seq(), Seq(2));
    assert_eq!(client.pending(), 1);
}

#[test]
fn own_earlier_entry_met_again_from_the_base_is_applied() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let one = client.new_ids(1).unwrap();
    let two = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(one, "one"), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &insert(one, "one")),
            20,
        )
        .unwrap();
    client
        .local(&mut doc, insert(two, "two"), Mode::ShowAtOnce, 30)
        .unwrap();

    // After a drop the server sends the log from the base again.
    client.disconnected(40);
    client.connected(50);
    client.receive(&mut doc, &joined_kept(1), 50).unwrap();
    let step = client.receive(&mut doc, &catchup(0, 0, 1), 50).unwrap();
    assert!(step.events.contains(&Event::LoadBase {
        revision: None,
        at: Seq(0),
        compact: false,
    }));
    client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &insert(one, "one")),
            60,
        )
        .unwrap();
    doc = StandIn::new("a");
    let step = client.base_ready(&mut doc, 70).unwrap();
    assert!(step.events.iter().any(|event| matches!(
        event,
        Event::Applied {
            seq: Seq(1),
            own: true,
            ..
        }
    )));
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(client.pending(), 1);
    assert_eq!(client.agreed_seq(), Seq(1));
    assert_eq!(doc.lines(), vec!["one", "two"]);
    let resent = sent(&step.send);
    assert_eq!(resent.len(), 1);
    assert_eq!(resent[0]["local"], 2);
    assert_eq!(resent[0]["seen"], 1);
}

// ---- Task 5: joining, resending, the heartbeat and pacing ----

fn joined_as(participant: u32, place: Value, can_edit: bool) -> String {
    let mut frame: Value = serde_json::from_str(&joined(participant)).unwrap();
    frame["place"] = place;
    frame["can_edit"] = json!(can_edit);
    frame.to_string()
}

/// The entry frames among `frames`.
fn entries(frames: &[String]) -> Vec<Value> {
    sent(frames)
        .into_iter()
        .filter(|frame| frame["type"] == "entry")
        .collect()
}

fn heartbeats(frames: &[String]) -> Vec<String> {
    frames
        .iter()
        .filter(|frame| frame.contains("\"heartbeat\""))
        .cloned()
        .collect()
}

/// A `StandIn` that records who each applied change was shown as coming from.
struct Recording {
    doc: StandIn,
    applied: Vec<(Option<Seq>, ParticipantNo, bool)>,
}

impl LiveEditor for Recording {
    type Snapshot = StandIn;

    fn snapshot(&self) -> StandIn {
        self.doc.snapshot()
    }

    fn restore(&mut self, snapshot: &StandIn) {
        self.doc.restore(snapshot);
    }

    fn apply(&mut self, entry: &EntryView<'_>) -> Result<Outcome, Crash> {
        self.applied.push((entry.seq, entry.participant, entry.own));
        self.doc.apply(entry)
    }
}

#[test]
fn join_from_nothing_loads_the_base() {
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    let join: Value = serde_json::from_str(&client.connected(0)[0]).unwrap();
    assert_eq!(join["type"], "live_join");
    assert_eq!(join["protocol"], protocol::live::LIVE_PROTOCOL);
    assert_eq!(join["format"], FORMAT);
    assert_eq!(client.phase(), Phase::Joining);
    client.receive(&mut doc, &joined(1), 0).unwrap();
    let step = client.receive(&mut doc, &catchup(0, 0, 2), 0).unwrap();
    assert_eq!(
        step.events,
        vec![Event::LoadBase {
            revision: None,
            at: Seq(0),
            compact: false,
        }]
    );
    assert_eq!(client.phase(), Phase::LoadingBase);
    client.base_ready(&mut doc, 10).unwrap();
    assert_eq!(client.phase(), Phase::CatchingUp);
    client
        .receive(
            &mut doc,
            &entry(1, 2, other(2), 1, 0, &insert(LiveId(2, 0), "x")),
            20,
        )
        .unwrap();
    assert_eq!(client.phase(), Phase::CatchingUp);
    client
        .receive(
            &mut doc,
            &entry(2, 2, other(2), 2, 1, &insert(LiveId(2, 1), "y")),
            20,
        )
        .unwrap();
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(client.agreed_seq(), Seq(2));
    assert_eq!(doc.lines(), vec!["x", "y"]);
}

#[test]
fn rejoin_with_kept_place_catches_up_from_seen() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    for seq in 1..=3u64 {
        client
            .receive(
                &mut doc,
                &entry(
                    seq,
                    2,
                    other(2),
                    seq,
                    seq - 1,
                    &insert(LiveId(2, seq as u32), "x"),
                ),
                10,
            )
            .unwrap();
    }
    client.disconnected(20);
    assert_eq!(client.phase(), Phase::Offline);
    let join: Value = serde_json::from_str(&client.connected(30)[0]).unwrap();
    assert_eq!(join["seen"], 3);
    assert_eq!(join["resume"]["participant"], 1);
    client.receive(&mut doc, &joined_kept(1), 30).unwrap();
    let step = client.receive(&mut doc, &catchup(0, 3, 4), 30).unwrap();
    assert!(
        !step
            .events
            .iter()
            .any(|event| matches!(event, Event::LoadBase { .. }))
    );
    assert_eq!(client.phase(), Phase::CatchingUp);
    client
        .receive(
            &mut doc,
            &entry(4, 2, other(2), 4, 3, &insert(LiveId(2, 9), "y")),
            40,
        )
        .unwrap();
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(doc.lines(), vec!["x", "x", "x", "y"]);
}

#[test]
fn reconnect_resends_only_unconfirmed() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let mut payloads = Vec::new();
    for text in ["one", "two", "three"] {
        let id = client.new_ids(1).unwrap();
        let payload = insert(id, text);
        let step = client
            .local(&mut doc, payload.clone(), Mode::ShowAtOnce, 10)
            .unwrap();
        assert_eq!(entries(&step.send).len(), 1);
        payloads.push(payload);
    }
    client.disconnected(20);
    client.connected(30);
    client.receive(&mut doc, &joined_kept(1), 30).unwrap();
    let step = client.receive(&mut doc, &catchup(0, 0, 1), 30).unwrap();
    assert!(step.send.is_empty(), "nothing goes before the head");
    assert_eq!(client.tick(31), Vec::<String>::new());
    // The server stored local 1 before the drop.
    let step = client
        .receive(
            &mut doc,
            &entry(1, 1, client.client(), 1, 0, &payloads[0]),
            40,
        )
        .unwrap();
    assert_eq!(client.phase(), Phase::Live);
    let resent = entries(&step.send);
    assert_eq!(resent.len(), 2);
    assert_eq!(resent[0]["local"], 2);
    assert_eq!(resent[0]["payload"], payloads[1]);
    assert_eq!(resent[1]["local"], 3);
    assert_eq!(resent[1]["payload"], payloads[2]);
    assert_eq!(client.pending(), 2);
    assert_eq!(doc.lines(), vec!["one", "two", "three"]);
    // Nothing is sent twice on the same connection.
    assert!(entries(&client.tick(5_000)).is_empty());
}

#[test]
fn returning_client_keeps_waiting_changes() {
    let mut doc = Recording {
        doc: StandIn::new("a"),
        applied: Vec::new(),
    };
    let mut client = live(&mut doc, 2);
    let first = client.new_ids(1).unwrap();
    assert_eq!(first, LiveId(2, 0));
    client
        .local(&mut doc, insert(first, "one"), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .receive(
            &mut doc,
            &entry(1, 3, other(3), 1, 0, &insert(LiveId(3, 0), "x")),
            20,
        )
        .unwrap();
    let second = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(second, "two"), Mode::ShowAtOnce, 30)
        .unwrap();

    // The place expired while the client was away.
    client.disconnected(40);
    let join: Value = serde_json::from_str(&client.connected(200_000)[0]).unwrap();
    assert_eq!(join["resume"]["participant"], 2);
    let mark = doc.applied.len();
    let step = client
        .receive(
            &mut doc,
            &joined_as(5, json!({ "is": "returning", "previous": 2 }), true),
            200_000,
        )
        .unwrap();
    assert!(step.events.contains(&Event::Returned {
        previous: ParticipantNo(2),
        now: ParticipantNo(5),
    }));
    assert_eq!(client.participant(), Some(ParticipantNo(5)));
    assert_eq!(client.resume().unwrap().participant, ParticipantNo(5));
    let catchup = client
        .receive(&mut doc, &catchup(0, 1, 1), 200_000)
        .unwrap();
    assert!(entries(&catchup.send).is_empty());
    let ready = client
        .receive(&mut doc, r#"{"type":"return_ready","through":2}"#, 200_000)
        .unwrap();
    // The waiting changes are shown again under the new number.
    let rerun: Vec<_> = doc.applied[mark..]
        .iter()
        .filter(|(seq, _, _)| seq.is_none())
        .collect();
    assert_eq!(rerun.len(), 2);
    assert!(
        rerun
            .iter()
            .all(|(_, participant, own)| *participant == ParticipantNo(5) && *own)
    );
    assert_eq!(doc.doc.lines(), vec!["x", "one", "two"]);

    assert_eq!(client.phase(), Phase::Live);
    let resent = entries(&ready.send);
    assert_eq!(resent.len(), 2);
    assert_eq!(resent[0]["local"], 1);
    assert_eq!(resent[0]["seen"], 0);
    assert_eq!(resent[1]["local"], 2);
    assert_eq!(resent[1]["seen"], 1);
    assert_eq!(client.new_ids(1).unwrap(), LiveId(5, 0));
}

#[test]
fn non_checkpoint_returning_client_holds_resends_until_return_ready() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 2);
    let saved = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(saved, "saved"), Mode::ShowAtOnce, 10)
        .unwrap();

    client.disconnected(20);
    let join: Value = serde_json::from_str(&client.connected(30)[0]).unwrap();
    assert_eq!(join["returning_through"], 1);
    client
        .receive(
            &mut doc,
            &joined_as(5, json!({ "is": "returning", "previous": 2 }), true),
            30,
        )
        .unwrap();
    let step = client.receive(&mut doc, &catchup(0, 0, 0), 30).unwrap();
    assert!(entries(&step.send).is_empty());

    let ordinary = client.new_ids(1).unwrap();
    let step = client
        .local(&mut doc, insert(ordinary, "ordinary"), Mode::ShowAtOnce, 40)
        .unwrap();
    assert!(entries(&step.send).is_empty());
    assert!(entries(&client.tick(50)).is_empty());

    let step = client
        .receive(&mut doc, r#"{"type":"return_ready","through":1}"#, 60)
        .unwrap();
    assert_eq!(
        step.events,
        vec![Event::ReturnReady {
            through: LocalNo(1)
        }]
    );
    let resent = entries(&step.send);
    assert_eq!(resent.len(), 2);
    assert_eq!(resent[0]["local"], 1);
    assert_eq!(resent[1]["local"], 2);
}

#[test]
fn non_checkpoint_returning_client_keeps_the_barrier_across_a_reconnect() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 2);
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "saved"), Mode::ShowAtOnce, 10)
        .unwrap();
    client.disconnected(20);
    client.connected(30);
    client
        .receive(
            &mut doc,
            &joined_as(5, json!({ "is": "returning", "previous": 2 }), true),
            30,
        )
        .unwrap();
    client.receive(&mut doc, &catchup(0, 0, 0), 30).unwrap();

    client.disconnected(40);
    let join: Value = serde_json::from_str(&client.connected(50)[0]).unwrap();
    assert_eq!(join["returning_through"], 1);
    client.receive(&mut doc, &joined_kept(5), 50).unwrap();
    let step = client.receive(&mut doc, &catchup(0, 0, 0), 50).unwrap();
    assert!(entries(&step.send).is_empty());

    let step = client
        .receive(&mut doc, r#"{"type":"return_ready","through":1}"#, 60)
        .unwrap();
    assert_eq!(entries(&step.send).len(), 1);
}

#[test]
fn access_loss_discards_the_return_barrier() {
    let mut doc = StandIn::new("a");
    let mut client = checkpoint_live(&mut doc, 2);
    let saved = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(saved, "saved"), Mode::ShowAtOnce, 10)
        .unwrap();
    client.disconnected(20);
    client.connected(30);
    client
        .receive(
            &mut doc,
            &joined_as(5, json!({ "is": "returning", "previous": 2 }), true),
            30,
        )
        .unwrap();
    client.receive(&mut doc, &catchup(0, 0, 0), 30).unwrap();

    client
        .receive(&mut doc, r#"{"type":"access","can_edit":false}"#, 40)
        .unwrap();
    client
        .receive(&mut doc, r#"{"type":"access","can_edit":true}"#, 50)
        .unwrap();
    let fresh = client.new_ids(1).unwrap();
    let step = client
        .local(&mut doc, insert(fresh, "fresh"), Mode::ShowAtOnce, 60)
        .unwrap();
    assert_eq!(entries(&step.send).len(), 1);
    assert_eq!(client.pending(), 1);

    assert_eq!(
        client
            .receive(&mut doc, r#"{"type":"return_ready","through":1}"#, 70)
            .unwrap(),
        Step::default()
    );
}

#[derive(Clone)]
struct ParticipantSensitive(Vec<u32>);

impl LiveEditor for ParticipantSensitive {
    type Snapshot = Vec<u32>;

    fn snapshot(&self) -> Self::Snapshot {
        self.0.clone()
    }

    fn restore(&mut self, snapshot: &Self::Snapshot) {
        self.0.clone_from(snapshot);
    }

    fn apply(&mut self, entry: &EntryView<'_>) -> Result<Outcome, Crash> {
        self.0.push(entry.participant.0);
        Ok(Outcome {
            effect: Effect::Applied,
            read_stamp: false,
        })
    }
}

#[test]
fn archive_return_preserves_the_old_participant_shown_copy() {
    let mut doc = ParticipantSensitive(Vec::new());
    let mut client = checkpoint_live(&mut doc, 2);
    client
        .local(&mut doc, "saved".to_owned(), Mode::ShowAtOnce, 10)
        .unwrap();
    assert_eq!(doc.0, vec![2]);
    client.disconnected(20);
    client.connected(30);
    client
        .receive(
            &mut doc,
            &joined_as(5, json!({ "is": "returning", "previous": 2 }), true),
            30,
        )
        .unwrap();

    client
        .receive(&mut doc, r#"{"type":"archive_return","current":null}"#, 40)
        .unwrap();
    assert_eq!(doc.0, vec![2]);
}

#[test]
fn non_checkpoint_archive_return_is_emitted_before_base_load() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 2);
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "old shown copy"), Mode::ShowAtOnce, 10)
        .unwrap();
    client.disconnected(20);
    client.connected(30);
    client
        .receive(
            &mut doc,
            &joined_as(5, json!({ "is": "returning", "previous": 2 }), true),
            30,
        )
        .unwrap();

    let archive = client
        .receive(
            &mut doc,
            r#"{"type":"archive_return","current":"current-revision"}"#,
            40,
        )
        .unwrap();
    assert_eq!(
        archive.events,
        vec![Event::ArchiveReturn {
            current: Some("current-revision".to_owned()),
        }]
    );
    assert_eq!(doc.lines(), vec!["old shown copy"]);

    let catchup = client.receive(&mut doc, &catchup(0, 0, 0), 50).unwrap();
    assert_eq!(
        catchup.events,
        vec![Event::LoadBase {
            revision: None,
            at: Seq(0),
            compact: false,
        }]
    );
}

#[test]
fn archive_return_outside_a_return_handshake_is_rejected_without_mutation() {
    let mut doc = StandIn::new("a");
    let mut client = checkpoint_live(&mut doc, 2);
    let error = client
        .receive(&mut doc, r#"{"type":"archive_return","current":null}"#, 10)
        .unwrap_err();
    assert!(matches!(error, ClientError::Desync(_)));
    assert_eq!(client.phase(), Phase::Live);
    assert!(client.can_edit());
    assert!(doc.lines().is_empty());
}

#[test]
fn heartbeat_every_minute_whatever_else_is_sent() {
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    let start = 1_000;
    client.connected(start);
    client.receive(&mut doc, &joined(1), start).unwrap();
    client.receive(&mut doc, &empty_catchup(), start).unwrap();
    client.base_ready(&mut doc, start).unwrap();
    client
        .receive(
            &mut doc,
            &entry(1, 2, other(2), 1, 0, &insert(LiveId(2, 0), "x")),
            start + 5,
        )
        .unwrap();
    for at in [10_000, 30_000, 59_000] {
        let id = client.new_ids(1).unwrap();
        let step = client
            .local(&mut doc, insert(id, "x"), Mode::ShowAtOnce, start + at)
            .unwrap();
        assert_eq!(entries(&step.send).len(), 1);
        assert!(heartbeats(&client.tick(start + at)).is_empty());
    }
    assert!(heartbeats(&client.tick(start + 59_999)).is_empty());
    let frames = client.tick(start + 60_000);
    assert_eq!(frames, vec![r#"{"type":"heartbeat","seen":1}"#.to_owned()]);
    assert!(client.tick(start + 60_001).is_empty());
    assert!(heartbeats(&client.tick(start + 119_999)).is_empty());
    assert_eq!(heartbeats(&client.tick(start + 120_000)).len(), 1);
}

#[test]
fn sending_is_paced() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let now = 10_000;
    let mut first = Vec::new();
    for _ in 0..50 {
        let id = client.new_ids(1).unwrap();
        let step = client
            .local(&mut doc, insert(id, "x"), Mode::ShowAtOnce, now)
            .unwrap();
        first.extend(entries(&step.send));
    }
    assert_eq!(first.len(), 20);
    assert_eq!(doc.lines().len(), 50, "every change is shown at once");
    assert!(entries(&client.tick(now + 999)).is_empty());
    let second = entries(&client.tick(now + 1_000));
    assert_eq!(second.len(), 20);
    assert!(entries(&client.tick(now + 1_500)).is_empty());
    let third = entries(&client.tick(now + 2_000));
    assert_eq!(third.len(), 10);
    let locals: Vec<u64> = first
        .iter()
        .chain(&second)
        .chain(&third)
        .map(|frame| frame["local"].as_u64().unwrap())
        .collect();
    assert_eq!(locals, (1..=50).collect::<Vec<u64>>());
    assert!(entries(&client.tick(now + 3_000)).is_empty());
}

#[test]
fn viewer_never_sends_entries() {
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    client.connected(0);
    client
        .receive(&mut doc, &joined_as(1, json!({ "is": "new" }), false), 0)
        .unwrap();
    client.receive(&mut doc, &empty_catchup(), 0).unwrap();
    client.base_ready(&mut doc, 0).unwrap();
    assert_eq!(client.phase(), Phase::Live);
    assert!(!client.can_edit());
    assert_eq!(
        client
            .local(&mut doc, insert(LiveId(1, 0), "a"), Mode::ShowAtOnce, 10)
            .unwrap_err(),
        LocalError::ReadOnly
    );
    let step = client
        .receive(
            &mut doc,
            &entry(1, 2, other(2), 1, 0, &insert(LiveId(2, 0), "x")),
            20,
        )
        .unwrap();
    assert!(step.send.is_empty());
    assert_eq!(doc.lines(), vec!["x"]);
    let frames = client.tick(60_000);
    assert_eq!(frames, vec![r#"{"type":"heartbeat","seen":1}"#.to_owned()]);
}

#[test]
fn rejoining_as_viewer_drops_waiting_changes() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "one"), Mode::ShowAtOnce, 10)
        .unwrap();
    client.disconnected(20);
    client.connected(30);
    // The person became a viewer while the connection was down.
    let step = client
        .receive(&mut doc, &joined_as(1, json!({ "is": "kept" }), false), 30)
        .unwrap();
    assert!(step.events.contains(&Event::DroppedPending { count: 1 }));
    assert_eq!(client.pending(), 0);
    assert!(doc.lines().is_empty());
    let step = client.receive(&mut doc, &catchup(0, 0, 0), 30).unwrap();
    assert_eq!(client.phase(), Phase::Live);
    assert!(step.send.is_empty());
    assert!(entries(&client.tick(5_000)).is_empty());
}

#[test]
fn closed_client_refuses_everything() {
    let last_frames = [
        json!({ "type": "removed", "reason": "access_revoked" }).to_string(),
        json!({ "type": "incompatible", "protocol": 1, "format": "other/1" }).to_string(),
        json!({ "type": "cannot_open", "seq": 1 }).to_string(),
    ];
    for last in &last_frames {
        let mut doc = StandIn::new("a");
        let mut client = live(&mut doc, 1);
        let id = client.new_ids(1).unwrap();
        client
            .local(&mut doc, insert(id, "one"), Mode::ShowAtOnce, 10)
            .unwrap();
        let step = client.receive(&mut doc, last, 20).unwrap();
        assert_eq!(step.events.len(), 1);
        assert!(step.send.is_empty());
        assert_eq!(client.phase(), Phase::Closed);

        assert!(client.connected(30).is_empty());
        assert!(client.tick(1_000_000).is_empty());
        assert_eq!(
            client
                .local(&mut doc, insert(LiveId(1, 5), "two"), Mode::ShowAtOnce, 40)
                .unwrap_err(),
            LocalError::NotLive
        );
        let frame = entry(1, 2, other(2), 1, 0, &insert(LiveId(2, 0), "x"));
        assert_eq!(
            client.receive(&mut doc, &frame, 50).unwrap(),
            Default::default()
        );
        assert_eq!(
            client.receive(&mut doc, "not json", 50).unwrap(),
            Default::default()
        );
        assert!(client.base_ready(&mut doc, 60).is_err());
        assert!(client.new_ids(1).is_err());
        assert_eq!(client.leave(), None);
        client.disconnected(70);
        assert_eq!(client.phase(), Phase::Closed);
        assert_eq!(doc.lines(), vec!["one"]);
    }
}

#[test]
fn leave_sends_one_frame_and_closes() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    assert_eq!(client.leave(), Some(r#"{"type":"leave"}"#.to_owned()));
    assert_eq!(client.phase(), Phase::Closed);
    assert_eq!(client.leave(), None);
    assert!(client.tick(120_000).is_empty());
}

#[test]
fn expired_client_can_join_again() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "one"), Mode::ShowAtOnce, 10)
        .unwrap();
    let step = client
        .receive(&mut doc, &json!({ "type": "expired" }).to_string(), 20)
        .unwrap();
    assert_eq!(step.events, vec![Event::Expired]);
    assert_eq!(client.phase(), Phase::Offline);
    assert!(client.tick(200_000).is_empty());
    let join = client.connected(200_000);
    assert_eq!(join.len(), 1);
    let join: Value = serde_json::from_str(&join[0]).unwrap();
    assert_eq!(join["type"], "live_join");
    assert_eq!(join["resume"]["participant"], 1);
    assert_eq!(join["seen"], 0);
    assert_eq!(client.phase(), Phase::Joining);
    assert_eq!(client.pending(), 1);
}

#[test]
fn incompatible_format_closes() {
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    client.connected(0);
    let step = client
        .receive(
            &mut doc,
            &json!({ "type": "incompatible", "protocol": 1, "format": "grid/1" }).to_string(),
            0,
        )
        .unwrap();
    assert_eq!(
        step.events,
        vec![Event::Incompatible {
            protocol: 1,
            format: "grid/1".to_owned(),
        }]
    );
    assert_eq!(client.phase(), Phase::Closed);
    assert!(client.connected(10).is_empty());
}

#[test]
fn participant_zero_is_refused() {
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    client.connected(0);
    assert!(matches!(
        client.receive(&mut doc, &joined(0), 0).unwrap_err(),
        ClientError::Desync(_)
    ));
    assert_eq!(client.participant(), None);
    assert_eq!(client.resume(), None);
    assert!(client.new_ids(1).is_err());
    // Without an accepted join the catch-up is out of step too, so the client never goes live.
    assert!(matches!(
        client.receive(&mut doc, &empty_catchup(), 0).unwrap_err(),
        ClientError::Desync(_)
    ));
    assert_eq!(client.phase(), Phase::Joining);
}

#[test]
fn kept_place_under_another_number_is_desync() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    client.disconnected(10);
    client.connected(20);
    assert!(matches!(
        client.receive(&mut doc, &joined_kept(4), 20).unwrap_err(),
        ClientError::Desync(_)
    ));
    assert_eq!(client.participant(), Some(ParticipantNo(1)));
    assert_eq!(client.new_ids(1).unwrap(), LiveId(1, 0));
}

// ---- Task 5, fix round 1 ----

#[test]
fn clock_going_backwards_does_not_stall() {
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    let start = 100_000;
    client.connected(start);
    client.receive(&mut doc, &joined(1), start).unwrap();
    client.receive(&mut doc, &empty_catchup(), start).unwrap();
    client.base_ready(&mut doc, start).unwrap();
    let mut first = 0;
    for _ in 0..21 {
        let id = client.new_ids(1).unwrap();
        let step = client
            .local(&mut doc, insert(id, "x"), Mode::ShowAtOnce, start)
            .unwrap();
        first += entries(&step.send).len();
    }
    assert_eq!(first, 20);
    // The host's clock jumps back by 95 seconds.
    let frames = client.tick(5_000);
    assert_eq!(entries(&frames).len(), 1, "the pace window starts again");
    assert!(heartbeats(&frames).is_empty());
    assert!(heartbeats(&client.tick(64_999)).is_empty());
    assert_eq!(heartbeats(&client.tick(65_000)).len(), 1);
    assert_eq!(heartbeats(&client.tick(125_000)).len(), 1);
}

#[test]
fn rerun_under_new_number_is_not_folded_as_stored() {
    let mut doc = Recording {
        doc: StandIn::new("a"),
        applied: Vec::new(),
    };
    let mut client = live(&mut doc, 2);
    let id = client.new_ids(1).unwrap();
    let payload = insert(id, "one");
    client
        .local(&mut doc, payload.clone(), Mode::ShowAtOnce, 10)
        .unwrap();
    // The server stored it under participant 2, then the place expired before it was confirmed.
    client.disconnected(20);
    client.connected(200_000);
    client
        .receive(
            &mut doc,
            &joined_as(5, json!({ "is": "returning", "previous": 2 }), true),
            200_000,
        )
        .unwrap();
    client
        .receive(&mut doc, &catchup(0, 0, 1), 200_000)
        .unwrap();
    client
        .receive(&mut doc, r#"{"type":"return_ready","through":1}"#, 200_000)
        .unwrap();
    let mark = doc.applied.len();
    client
        .receive(
            &mut doc,
            &entry(1, 2, client.client(), 1, 0, &payload),
            200_010,
        )
        .unwrap();
    // The stored entry is applied as stored, under participant 2, not folded from the re-run.
    assert!(
        doc.applied[mark..].contains(&(Some(Seq(1)), ParticipantNo(2), true)),
        "applied: {:?}",
        &doc.applied[mark..]
    );
    assert_eq!(client.pending(), 0);
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(doc.doc.lines(), vec!["one"]);
}

#[test]
fn pace_window_carries_across_a_reconnect() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let now = 10_000;
    for _ in 0..20 {
        let id = client.new_ids(1).unwrap();
        client
            .local(&mut doc, insert(id, "x"), Mode::ShowAtOnce, now)
            .unwrap();
    }
    client.disconnected(now + 100);
    client.connected(now + 200);
    client
        .receive(&mut doc, &joined_kept(1), now + 200)
        .unwrap();
    let step = client
        .receive(&mut doc, &catchup(0, 0, 0), now + 200)
        .unwrap();
    assert!(entries(&step.send).is_empty(), "the window is still full");
    assert!(entries(&client.tick(now + 999)).is_empty());
    assert_eq!(entries(&client.tick(now + 1_000)).len(), 20);
}

#[test]
fn server_heartbeat_interval_is_clamped() {
    let mut doc = StandIn::new("a");
    for (given, due) in [(0u64, 1_000u64), (500_000, 60_000)] {
        let mut client: LiveClient<StandIn> = LiveClient::new(config());
        client.connected(0);
        let mut frame: Value = serde_json::from_str(&joined(1)).unwrap();
        frame["heartbeat_ms"] = json!(given);
        client.receive(&mut doc, &frame.to_string(), 0).unwrap();
        client.receive(&mut doc, &empty_catchup(), 0).unwrap();
        client.base_ready(&mut doc, 0).unwrap();
        assert!(heartbeats(&client.tick(due - 1)).is_empty());
        assert_eq!(heartbeats(&client.tick(due)).len(), 1);
    }
}

// ---- Task 6: crashes and cancellation ----

fn crash_if(device: &str) -> String {
    StandIn::op(&StandInOp::CrashIf {
        device: device.to_owned(),
    })
}

/// A cancel record at `seq` for the change at `cancels`.
fn cancel(seq: u64, cancels: u64) -> String {
    json!({
        "type": "entry",
        "entry": {
            "seq": seq,
            "at_ms": 1_000 + seq as i64,
            "seed": 0,
            "kind": "cancel",
            "cancels": cancels,
            "reports": 1,
        }
    })
    .to_string()
}

/// A change as a catch-up sends it once it was cancelled: empty, and marked.
fn cancelled(seq: u64, participant: u32, client: ClientId, local: u64, seen: u64) -> String {
    let mut frame: Value =
        serde_json::from_str(&entry(seq, participant, client, local, seen, "")).unwrap();
    frame["entry"]["cancelled"] = json!(true);
    frame.to_string()
}

fn config_crashed(at: u64) -> LiveConfig {
    LiveConfig {
        format: FORMAT.to_owned(),
        crashed_at: Some(Seq(at)),
    }
}

/// A `StandIn` that keeps the crash note as a host would, and records what it applied.
struct Noting {
    doc: StandIn,
    note: Option<Seq>,
    applied: Vec<Option<Seq>>,
}

impl Noting {
    fn new(device: &str) -> Noting {
        Noting {
            doc: StandIn::new(device),
            note: None,
            applied: Vec::new(),
        }
    }
}

impl LiveEditor for Noting {
    type Snapshot = StandIn;

    fn snapshot(&self) -> StandIn {
        self.doc.snapshot()
    }

    fn restore(&mut self, snapshot: &StandIn) {
        self.doc.restore(snapshot);
    }

    fn apply(&mut self, entry: &EntryView<'_>) -> Result<Outcome, Crash> {
        self.applied.push(entry.seq);
        self.doc.apply(entry)
    }

    fn note_applying(&mut self, seq: Option<Seq>) {
        self.note = seq;
    }
}

const ANN: u128 = 1;

/// Entries 1 and 2 ("one", "two") from Ann, participant 1.
fn first_two() -> [String; 2] {
    [
        entry(1, 1, other(ANN), 1, 0, &insert(LiveId(1, 0), "one")),
        entry(2, 1, other(ANN), 2, 1, &insert(LiveId(1, 1), "two")),
    ]
}

fn crash_three() -> String {
    entry(3, 1, other(ANN), 3, 2, &crash_if("b"))
}

fn four() -> String {
    entry(4, 1, other(ANN), 4, 3, &insert(LiveId(1, 3), "four"))
}

#[test]
fn crash_stalls_and_reports() {
    let mut doc = Noting::new("b");
    let mut client = live(&mut doc, 2);
    for frame in first_two() {
        client.receive(&mut doc, &frame, 5).unwrap();
    }
    let step = client.receive(&mut doc, &crash_three(), 10).unwrap();
    assert_eq!(client.phase(), Phase::Stalled { at: Seq(3) });
    assert_eq!(step.send, vec![r#"{"type":"report","seq":3}"#.to_owned()]);
    assert!(step.events.contains(&Event::Crashed { seq: Seq(3) }));
    assert_eq!(
        doc.note,
        Some(Seq(3)),
        "the crash note stays until a verdict"
    );
    assert_eq!(client.agreed_seq(), Seq(2));

    // Entry 4 is held, not applied.
    let step = client.receive(&mut doc, &four(), 20).unwrap();
    assert_eq!(step, Default::default());
    assert_eq!(doc.doc.lines(), vec!["one", "two"]);
    assert!(!doc.applied.contains(&Some(Seq(4))));
    assert_eq!(client.phase(), Phase::Stalled { at: Seq(3) });

    // The heartbeat never claims the client moved past the entry.
    assert_eq!(
        client.tick(60_000),
        vec![r#"{"type":"heartbeat","seen":2}"#.to_owned()]
    );
    // No change is taken while stalled.
    assert_eq!(
        client
            .local(
                &mut doc,
                insert(LiveId(2, 0), "x"),
                Mode::ShowAtOnce,
                60_001
            )
            .unwrap_err(),
        LocalError::NotLive
    );
}

#[test]
fn restart_after_crash_stops_before_the_entry() {
    let mut doc = Noting::new("b");
    let mut client: LiveClient<Noting> = LiveClient::new(config_crashed(3));
    let join: Value = serde_json::from_str(&client.connected(0)[0]).unwrap();
    assert_eq!(join["seen"], Value::Null);
    assert_eq!(join["resume"], Value::Null);
    client.receive(&mut doc, &joined(4), 0).unwrap();
    let step = client.receive(&mut doc, &catchup(0, 0, 4), 0).unwrap();
    assert!(step.events.contains(&Event::LoadBase {
        revision: None,
        at: Seq(0),
        compact: false,
    }));
    for frame in first_two() {
        client.receive(&mut doc, &frame, 0).unwrap();
    }
    client.receive(&mut doc, &crash_three(), 0).unwrap();
    client.receive(&mut doc, &four(), 0).unwrap();
    doc.doc = StandIn::new("b");
    let step = client.base_ready(&mut doc, 10).unwrap();
    assert_eq!(doc.applied, vec![Some(Seq(1)), Some(Seq(2))]);
    assert_eq!(doc.doc.lines(), vec!["one", "two"]);
    assert_eq!(step.send, vec![r#"{"type":"report","seq":3}"#.to_owned()]);
    assert!(step.events.contains(&Event::Crashed { seq: Seq(3) }));
    assert_eq!(client.phase(), Phase::Stalled { at: Seq(3) });
    assert_eq!(client.agreed_seq(), Seq(2));
    assert_eq!(doc.note, Some(Seq(3)), "the note survives the catch-up");

    // Every later join reports it again until a verdict arrives.
    client.disconnected(20);
    let join: Value = serde_json::from_str(&client.connected(30)[0]).unwrap();
    assert_eq!(join["seen"], 2);
    client.receive(&mut doc, &joined_kept(4), 30).unwrap();
    client.receive(&mut doc, &catchup(0, 2, 4), 30).unwrap();
    let step = client.receive(&mut doc, &crash_three(), 30).unwrap();
    assert_eq!(step.send, vec![r#"{"type":"report","seq":3}"#.to_owned()]);
    assert_eq!(client.phase(), Phase::Stalled { at: Seq(3) });
    assert_eq!(doc.applied, vec![Some(Seq(1)), Some(Seq(2))]);
    assert_eq!(doc.note, Some(Seq(3)));
}

#[test]
fn cancel_unstalls_the_reporter() {
    // A reloaded client stalled before the entry: its editor is exactly the agreed state.
    let mut doc = Noting::new("b");
    doc.note = Some(Seq(3));
    let mut client: LiveClient<Noting> = LiveClient::new(config_crashed(3));
    client.connected(0);
    client.receive(&mut doc, &joined(4), 0).unwrap();
    client.receive(&mut doc, &catchup(0, 0, 3), 0).unwrap();
    client.base_ready(&mut doc, 0).unwrap();
    for frame in first_two() {
        client.receive(&mut doc, &frame, 0).unwrap();
    }
    client.receive(&mut doc, &crash_three(), 0).unwrap();
    client.receive(&mut doc, &four(), 5).unwrap();
    assert_eq!(client.phase(), Phase::Stalled { at: Seq(3) });

    let step = client.receive(&mut doc, &cancel(5, 3), 10).unwrap();
    assert!(step.send.is_empty(), "no resync is needed: {:?}", step.send);
    assert_eq!(doc.doc.lines(), vec!["one", "two", "four"]);
    assert!(!doc.applied.contains(&Some(Seq(3))));
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(client.agreed_seq(), Seq(5));
    assert_eq!(doc.note, None, "the verdict clears the crash note");
    assert!(step.events.iter().any(|event| matches!(
        event,
        Event::Applied {
            seq: Seq(4),
            own: false,
            ..
        }
    )));
}

#[test]
fn crash_while_going_back_keeps_waiting_changes_and_cancel_unstalls() {
    let mut doc = Noting::new("b");
    let mut client = live(&mut doc, 2);
    for frame in first_two() {
        client.receive(&mut doc, &frame, 5).unwrap();
    }
    let mine = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(mine, "mine"), Mode::ShowAtOnce, 6)
        .unwrap();
    // Ann's crashing entry arrives while a change waits, so the client goes back to apply it.
    let step = client.receive(&mut doc, &crash_three(), 10).unwrap();
    assert_eq!(step.send, vec![r#"{"type":"report","seq":3}"#.to_owned()]);
    assert_eq!(client.phase(), Phase::Stalled { at: Seq(3) });
    // What is shown is the agreed state with the waiting change, not the crash's leftovers.
    assert_eq!(doc.doc.lines(), vec!["one", "two", "mine"]);
    assert_eq!(client.pending(), 1);

    client.receive(&mut doc, &four(), 20).unwrap();
    let step = client.receive(&mut doc, &cancel(5, 3), 30).unwrap();
    assert!(step.send.iter().all(|frame| !frame.contains("resync")));
    assert_eq!(doc.doc.lines(), vec!["one", "two", "four", "mine"]);
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(client.agreed_seq(), Seq(5));
    assert_eq!(client.pending(), 1);
    assert_eq!(doc.note, None);
}

#[test]
fn cancel_after_a_crash_in_place_loads_the_base_again() {
    // With nothing waiting the entry was applied straight to the editor, which the crash may
    // have left half changed, so the client loads the base again rather than trust it.
    let mut doc = Noting::new("b");
    let mut client = live(&mut doc, 2);
    for frame in first_two() {
        client.receive(&mut doc, &frame, 5).unwrap();
    }
    client.receive(&mut doc, &crash_three(), 10).unwrap();
    client.receive(&mut doc, &four(), 20).unwrap();
    let step = client.receive(&mut doc, &cancel(5, 3), 30).unwrap();
    assert_eq!(step.send, vec![r#"{"type":"resync"}"#.to_owned()]);
    assert_eq!(client.phase(), Phase::Resyncing);
    assert_eq!(doc.note, None);

    let step = client.receive(&mut doc, &catchup(0, 0, 5), 40).unwrap();
    assert!(step.events.contains(&Event::LoadBase {
        revision: None,
        at: Seq(0),
        compact: false,
    }));
    doc.doc = StandIn::new("b");
    client.base_ready(&mut doc, 40).unwrap();
    let mut send = Vec::new();
    for frame in [
        first_two()[0].clone(),
        first_two()[1].clone(),
        cancelled(3, 1, other(ANN), 3, 2),
        four(),
        cancel(5, 3),
    ] {
        send.extend(client.receive(&mut doc, &frame, 40).unwrap().send);
    }
    assert!(send.is_empty(), "{send:?}");
    assert_eq!(doc.doc.lines(), vec!["one", "two", "four"]);
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(client.agreed_seq(), Seq(5));
}

#[test]
fn cancel_makes_others_resync() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 2);
    let three = entry(3, 1, other(ANN), 3, 2, &insert(LiveId(1, 2), "three"));
    for frame in first_two().iter().chain([&three]) {
        client.receive(&mut doc, frame, 5).unwrap();
    }
    let mine = client.new_ids(1).unwrap();
    let step = client
        .local(&mut doc, insert(mine, "mine"), Mode::ShowAtOnce, 6)
        .unwrap();
    assert_eq!(entries(&step.send).len(), 1);
    client.receive(&mut doc, &four(), 7).unwrap();
    assert_eq!(doc.lines(), vec!["one", "two", "three", "four", "mine"]);

    // Someone else's editor could not apply 3, and the server cancelled it.
    let step = client.receive(&mut doc, &cancel(5, 3), 10).unwrap();
    assert_eq!(step.send, vec![r#"{"type":"resync"}"#.to_owned()]);
    assert_eq!(client.phase(), Phase::Resyncing);
    // Entries that cross the resync are held, then dropped for the catch-up's copies.
    let six = entry(6, 3, other(3), 1, 5, &insert(LiveId(3, 0), "six"));
    client.receive(&mut doc, &six, 11).unwrap();

    let step = client.receive(&mut doc, &catchup(0, 0, 6), 20).unwrap();
    assert!(step.events.contains(&Event::LoadBase {
        revision: None,
        at: Seq(0),
        compact: false,
    }));
    doc = StandIn::new("a");
    client.base_ready(&mut doc, 20).unwrap();
    let log = [
        first_two()[0].clone(),
        first_two()[1].clone(),
        cancelled(3, 1, other(ANN), 3, 2),
        four(),
        cancel(5, 3),
        six,
    ];
    let mut sent_again = Vec::new();
    for frame in &log {
        let step = client.receive(&mut doc, frame, 20).unwrap();
        sent_again.extend(step.send);
    }
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(client.agreed_seq(), Seq(6));

    // A fresh replay without 3.
    let mut fresh = StandIn::new("fresh");
    for payload in [
        insert(LiveId(1, 0), "one"),
        insert(LiveId(1, 1), "two"),
        insert(LiveId(1, 3), "four"),
        insert(LiveId(3, 0), "six"),
    ] {
        fresh
            .apply(&EntryView {
                seq: None,
                participant: ParticipantNo(1),
                own: false,
                stamp: None,
                payload: &payload,
                rank: None,
                seen: Seq(0),
            })
            .unwrap();
    }
    let mut shown = fresh.lines();
    shown.push("mine".to_owned());
    // The waiting change is still shown, on top, and was not sent a second time.
    assert_eq!(doc.lines(), shown);
    assert_eq!(client.pending(), 1);
    assert!(entries(&sent_again).is_empty(), "{sent_again:?}");
    assert!(sent_again.iter().all(|frame| !frame.contains("resync")));
}

#[test]
fn cancel_of_an_entry_never_applied_does_not_resync() {
    // A client catching up from the base meets the change already cancelled.
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    client.connected(0);
    client.receive(&mut doc, &joined(2), 0).unwrap();
    client.receive(&mut doc, &catchup(0, 0, 5), 0).unwrap();
    client.base_ready(&mut doc, 0).unwrap();
    let mut send = Vec::new();
    for frame in [
        first_two()[0].clone(),
        first_two()[1].clone(),
        cancelled(3, 1, other(ANN), 3, 2),
        four(),
        cancel(5, 3),
    ] {
        send.extend(client.receive(&mut doc, &frame, 0).unwrap().send);
    }
    assert!(send.is_empty(), "{send:?}");
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(doc.lines(), vec!["one", "two", "four"]);
}

#[test]
fn restart_after_the_verdict_skips_the_cancelled_entry() {
    let mut doc = Noting::new("b");
    doc.note = Some(Seq(3));
    let mut client: LiveClient<Noting> = LiveClient::new(config_crashed(3));
    client.connected(0);
    client.receive(&mut doc, &joined(4), 0).unwrap();
    client.receive(&mut doc, &catchup(0, 0, 5), 0).unwrap();
    client.base_ready(&mut doc, 0).unwrap();
    let mut send = Vec::new();
    for frame in [
        first_two()[0].clone(),
        first_two()[1].clone(),
        cancelled(3, 1, other(ANN), 3, 2),
        four(),
        cancel(5, 3),
    ] {
        send.extend(client.receive(&mut doc, &frame, 0).unwrap().send);
    }
    assert!(send.is_empty(), "{send:?}");
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(doc.doc.lines(), vec!["one", "two", "four"]);
    assert_eq!(doc.note, None);
}

#[test]
fn cannot_open_closes() {
    let mut doc = Noting::new("b");
    let mut client = live(&mut doc, 2);
    for frame in first_two() {
        client.receive(&mut doc, &frame, 5).unwrap();
    }
    client.receive(&mut doc, &crash_three(), 10).unwrap();
    let step = client
        .receive(
            &mut doc,
            &json!({ "type": "cannot_open", "seq": 3 }).to_string(),
            20,
        )
        .unwrap();
    assert_eq!(step.events, vec![Event::CannotOpen { seq: Seq(3) }]);
    assert!(step.send.is_empty());
    assert_eq!(client.phase(), Phase::Closed);
    assert_eq!(doc.note, None, "the verdict clears the crash note");
    assert!(client.tick(120_000).is_empty());
    assert!(client.connected(130_000).is_empty());
    assert_eq!(
        client.receive(&mut doc, &four(), 140_000).unwrap(),
        Default::default()
    );
    assert_eq!(doc.doc.lines(), vec!["one", "two"]);
}

// ---- Task 6, fix round 1: the review's probes ----

fn damaging(device: &str) -> Noting {
    Noting {
        doc: StandIn::damaging(device),
        note: None,
        applied: Vec::new(),
    }
}

#[test]
fn verdict_held_while_the_base_loads_is_seen() {
    // I2: the cancel record arrives with the catch-up, before the host has loaded the base.
    let mut doc = damaging("b");
    doc.note = Some(Seq(3));
    let mut client: LiveClient<Noting> = LiveClient::new(config_crashed(3));
    client.connected(0);
    client.receive(&mut doc, &joined(4), 0).unwrap();
    client.receive(&mut doc, &catchup(0, 0, 4), 0).unwrap();
    for frame in [
        first_two()[0].clone(),
        first_two()[1].clone(),
        crash_three(),
        cancel(4, 3),
    ] {
        client.receive(&mut doc, &frame, 0).unwrap();
    }
    doc.doc = StandIn::damaging("b");
    let step = client.base_ready(&mut doc, 0).unwrap();
    assert_eq!(step.send, vec![r#"{"type":"report","seq":3}"#.to_owned()]);
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(client.agreed_seq(), Seq(4));
    assert_eq!(doc.note, None);
    client
        .receive(
            &mut doc,
            &entry(5, 1, other(ANN), 4, 4, &insert(LiveId(1, 3), "five")),
            0,
        )
        .unwrap();
    assert_eq!(doc.doc.lines(), vec!["one", "two", "five"]);
    assert!(!doc.applied.contains(&Some(Seq(3))));
}

#[test]
fn crash_note_survives_the_catch_up_after_a_restart() {
    // I3: entries applied before the stall must not wipe the host's note.
    let mut doc = damaging("b");
    doc.note = Some(Seq(3));
    let mut client: LiveClient<Noting> = LiveClient::new(config_crashed(3));
    client.connected(0);
    client.receive(&mut doc, &joined(4), 0).unwrap();
    client.receive(&mut doc, &catchup(0, 0, 3), 0).unwrap();
    doc.doc = StandIn::damaging("b");
    client.base_ready(&mut doc, 0).unwrap();
    for frame in first_two() {
        client.receive(&mut doc, &frame, 0).unwrap();
        assert_eq!(doc.note, Some(Seq(3)));
    }
    client.receive(&mut doc, &crash_three(), 0).unwrap();
    assert_eq!(client.phase(), Phase::Stalled { at: Seq(3) });
    assert_eq!(doc.note, Some(Seq(3)));
    assert_eq!(doc.doc.lines(), vec!["one", "two"]);
}

#[test]
fn own_crash_while_catching_up_from_the_base_is_a_crash_in_place() {
    // I1: with no copy yet, confirming a waiting change that is not shown applies it straight
    // to the editor, so a crash there must not make the damaged editor the agreed copy.
    let mut doc = damaging("b");
    let mut client = live(&mut doc, 2);
    let one = entry(1, 1, other(ANN), 1, 0, &insert(LiveId(1, 0), "one"));
    client.receive(&mut doc, &one, 1).unwrap();
    client
        .local(&mut doc, crash_if("b"), Mode::WaitForServer, 2)
        .unwrap();
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "mine"), Mode::ShowAtOnce, 3)
        .unwrap();
    client.disconnected(4);
    client.connected(5);
    client.receive(&mut doc, &joined_kept(2), 5).unwrap();
    // The server sends the log from the base; its entry 2 is this client's crashing change.
    client.receive(&mut doc, &catchup(0, 0, 2), 5).unwrap();
    let mine = entry(2, 2, client.client(), 1, 1, &crash_if("b"));
    client.receive(&mut doc, &one, 5).unwrap();
    client.receive(&mut doc, &mine, 5).unwrap();
    doc.doc = StandIn::damaging("b");
    let step = client.base_ready(&mut doc, 6).unwrap();
    assert_eq!(step.send, vec![r#"{"type":"report","seq":2}"#.to_owned()]);
    assert_eq!(client.phase(), Phase::Stalled { at: Seq(2) });

    // The verdict: the client does not trust the damaged editor and loads the base again.
    let step = client.receive(&mut doc, &cancel(3, 2), 7).unwrap();
    assert_eq!(step.send, vec![r#"{"type":"resync"}"#.to_owned()]);
    client.receive(&mut doc, &catchup(0, 0, 3), 8).unwrap();
    doc.doc = StandIn::damaging("b");
    client.base_ready(&mut doc, 8).unwrap();
    let mut cancelled_mine: Value = serde_json::from_str(&mine).unwrap();
    cancelled_mine["entry"]["payload"] = json!("");
    cancelled_mine["entry"]["cancelled"] = json!(true);
    for frame in [one, cancelled_mine.to_string(), cancel(3, 2)] {
        client.receive(&mut doc, &frame, 8).unwrap();
    }
    assert_eq!(client.phase(), Phase::Live);
    assert_eq!(doc.doc.lines(), vec!["one", "mine"]);
    assert_eq!(client.pending(), 1);
}

fn catchup_on(base: u64, revision: &str, from: u64, head: u64) -> String {
    json!({ "type": "catchup", "base": base, "revision": revision, "from": from, "head": head })
        .to_string()
}

/// A base named at exactly the client's position but with another revision replaced the
/// file from outside (S4): the client loads it rather than keep its own state. The same
/// revision again carries on as before.
#[test]
fn replaced_base_at_the_same_position_is_loaded() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    client
        .receive(
            &mut doc,
            &entry(1, 2, other(2), 1, 0, &insert(LiveId(2, 0), "x")),
            10,
        )
        .unwrap();
    assert_eq!(client.agreed_seq(), Seq(1));

    let step = client
        .receive(&mut doc, &catchup_on(1, "outside", 1, 1), 20)
        .unwrap();
    assert_eq!(client.phase(), Phase::LoadingBase);
    assert!(step.events.contains(&Event::LoadBase {
        revision: Some("outside".to_owned()),
        at: Seq(1),
        compact: false,
    }));
    client.base_ready(&mut doc, 30).unwrap();
    assert_eq!(client.phase(), Phase::Live);

    // Reconnecting onto the same base keeps the state.
    client.disconnected(40);
    client.connected(50);
    client.receive(&mut doc, &joined_kept(1), 60).unwrap();
    let step = client
        .receive(&mut doc, &catchup_on(1, "outside", 1, 1), 60)
        .unwrap();
    assert_eq!(client.phase(), Phase::Live);
    assert!(
        !step
            .events
            .iter()
            .any(|event| matches!(event, Event::LoadBase { .. }))
    );
}

/// A compacted base is loaded by a client whose state came from another session, even at its
/// own position, because its tables still hold the ids everyone else forgets. In the session
/// it loaded the base in, the same catch-up lets it carry on.
#[test]
fn compacted_base_is_loaded_by_a_state_from_another_session() {
    let compact_catchup = |base: u64| {
        json!({ "type": "catchup", "base": base, "revision": null, "from": base, "head": base, "compact": true })
            .to_string()
    };
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    client
        .receive(
            &mut doc,
            &entry(1, 2, other(2), 1, 0, &insert(LiveId(2, 0), "x")),
            10,
        )
        .unwrap();
    assert_eq!(client.agreed_seq(), Seq(1));

    // The session ended; the client comes back to a new one whose base is its own position.
    client.disconnected(20);
    client.connected(30);
    let mut next: Value = serde_json::from_str(&joined(3)).unwrap();
    next["session"] = json!("00000000-0000-0000-0000-0000000000bb");
    client.receive(&mut doc, &next.to_string(), 40).unwrap();
    let step = client.receive(&mut doc, &compact_catchup(1), 40).unwrap();
    assert_eq!(client.phase(), Phase::LoadingBase);
    assert!(step.events.contains(&Event::LoadBase {
        revision: None,
        at: Seq(1),
        compact: true,
    }));
    client.base_ready(&mut doc, 50).unwrap();
    assert_eq!(client.phase(), Phase::Live);

    // Reconnecting within that session keeps the state it loaded there.
    client.disconnected(60);
    client.connected(70);
    let mut kept: Value = serde_json::from_str(&joined_kept(3)).unwrap();
    kept["session"] = json!("00000000-0000-0000-0000-0000000000bb");
    client.receive(&mut doc, &kept.to_string(), 80).unwrap();
    let step = client.receive(&mut doc, &compact_catchup(1), 80).unwrap();
    assert_eq!(client.phase(), Phase::Live);
    assert!(
        !step
            .events
            .iter()
            .any(|event| matches!(event, Event::LoadBase { .. }))
    );
}

/// A join refused for now (the log is over its limit) is recoverable: the client goes offline
/// and keeps its work for a later join, and is not closed.
#[test]
fn unavailable_join_is_recoverable() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let id = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(id, "kept"), Mode::ShowAtOnce, 10)
        .unwrap();
    client.disconnected(20);
    client.connected(30);
    let frame = json!({ "type": "unavailable", "reason": "log_over_limit" }).to_string();
    let step = client.receive(&mut doc, &frame, 40).unwrap();
    assert!(step.events.contains(&Event::Unavailable {
        reason: protocol::live::UnavailableReason::LogOverLimit
    }));
    assert_eq!(client.phase(), Phase::Offline);
    assert_eq!(client.pending(), 1);
    assert_eq!(client.connected(50).len(), 1, "it can join again");
}

/// A change refused because changes wait for a major version stays waiting, shown, and is sent
/// again, in order, once changes resume.
#[test]
fn held_refusal_keeps_the_change_and_resends_it_after_the_hold() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let first = client.new_ids(1).unwrap();
    let second = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(first, "one"), Mode::ShowAtOnce, 10)
        .unwrap();
    client
        .local(&mut doc, insert(second, "two"), Mode::ShowAtOnce, 10)
        .unwrap();
    for local in [1, 2] {
        let held = json!({ "type": "refused", "local": local, "reason": "held" }).to_string();
        let step = client.receive(&mut doc, &held, 20).unwrap();
        assert!(step.send.is_empty());
    }
    assert_eq!(client.pending(), 2, "nothing is dropped");
    assert_eq!(doc.lines(), vec!["one", "two"]);
    let resumed = json!({ "type": "changes_resumed" }).to_string();
    let step = client.receive(&mut doc, &resumed, 30).unwrap();
    let resent = sent(&step.send);
    assert_eq!(resent.len(), 2);
    assert_eq!(
        (resent[0]["local"].clone(), resent[1]["local"].clone()),
        (json!(1), json!(2))
    );
}

/// Held changes wait for `changes_resumed`: neither a tick nor a new change sends them (or
/// anything after them) during the hold.
#[test]
fn held_change_is_not_resent_by_tick_before_resume() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let first = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(first, "one"), Mode::ShowAtOnce, 10)
        .unwrap();
    let held = json!({ "type": "refused", "local": 1, "reason": "held" }).to_string();
    let step = client.receive(&mut doc, &held, 20).unwrap();
    assert!(step.send.is_empty());
    for now in [2_000, 4_000, 6_000] {
        let frames = sent(&client.tick(now));
        assert!(
            frames.iter().all(|frame| frame["type"] != "entry"),
            "nothing is resent during the hold: {frames:?}"
        );
    }
    let second = client.new_ids(1).unwrap();
    let step = client
        .local(&mut doc, insert(second, "two"), Mode::ShowAtOnce, 7_000)
        .unwrap();
    assert!(
        sent(&step.send)
            .iter()
            .all(|frame| frame["type"] != "entry"),
        "a new change waits behind the held one"
    );
    assert!(
        sent(&client.tick(8_000))
            .iter()
            .all(|frame| frame["type"] != "entry")
    );
    let resumed = json!({ "type": "changes_resumed" }).to_string();
    let step = client.receive(&mut doc, &resumed, 9_000).unwrap();
    let resent = sent(&step.send);
    assert_eq!(resent.len(), 2);
    assert_eq!(
        (resent[0]["local"].clone(), resent[1]["local"].clone()),
        (json!(1), json!(2))
    );
}

/// During a pause (the log at its limit, or a major version at the head) queued changes wait,
/// shown, instead of going out to be refused; they go once changes resume.
#[test]
fn changes_paused_holds_queued_changes_until_resumed() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let paused = json!({ "type": "changes_paused", "entries": 5000, "bytes": 10 }).to_string();
    client.receive(&mut doc, &paused, 10).unwrap();
    let first = client.new_ids(1).unwrap();
    let step = client
        .local(&mut doc, insert(first, "one"), Mode::ShowAtOnce, 20)
        .unwrap();
    assert!(
        sent(&step.send).is_empty(),
        "nothing goes out to be refused"
    );
    assert!(
        sent(&client.tick(5_000))
            .iter()
            .all(|frame| frame["type"] != "entry")
    );
    assert_eq!(client.pending(), 1, "the change waits, shown");
    let step = client
        .receive(&mut doc, r#"{"type":"changes_resumed"}"#, 6_000)
        .unwrap();
    let resent = sent(&step.send);
    assert_eq!(resent.len(), 1);
    assert_eq!(resent[0]["local"], 1);
}

/// I5: a returning client that lost its batch with its edit right, then had a new change held,
/// is released by the `return_ready` of the discarded batch: nothing else would release it.
#[test]
fn return_ready_of_a_discarded_batch_releases_a_held_change() {
    let mut doc = StandIn::new("a");
    let mut client = checkpoint_live(&mut doc, 2);
    let saved = client.new_ids(1).unwrap();
    client
        .local(&mut doc, insert(saved, "saved"), Mode::ShowAtOnce, 10)
        .unwrap();
    client.disconnected(20);
    client.connected(30);
    client
        .receive(
            &mut doc,
            &joined_as(5, json!({ "is": "returning", "previous": 2 }), true),
            30,
        )
        .unwrap();
    client.receive(&mut doc, &catchup(0, 0, 0), 30).unwrap();
    client
        .receive(&mut doc, r#"{"type":"access","can_edit":false}"#, 40)
        .unwrap();
    client
        .receive(&mut doc, r#"{"type":"access","can_edit":true}"#, 50)
        .unwrap();
    let fresh = client.new_ids(1).unwrap();
    let step = client
        .local(&mut doc, insert(fresh, "fresh"), Mode::ShowAtOnce, 60)
        .unwrap();
    assert_eq!(entries(&step.send).len(), 1);
    let held = json!({ "type": "refused", "local": 2, "reason": "held" }).to_string();
    client.receive(&mut doc, &held, 70).unwrap();
    let step = client
        .receive(&mut doc, r#"{"type":"return_ready","through":1}"#, 80)
        .unwrap();
    let resent = entries(&step.send);
    assert_eq!(resent.len(), 1, "the held change goes again");
    assert_eq!(resent[0]["local"], 2);
}

/// C1: the server sends `return_ready` again on every join that names a batch; a client
/// holding no such batch (it was released already) ignores the repeat.
#[test]
fn a_repeated_return_ready_is_ignored() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let step = client
        .receive(&mut doc, r#"{"type":"return_ready","through":4}"#, 10)
        .unwrap();
    assert_eq!(step, Step::default());
    assert_eq!(client.phase(), Phase::Live);
}

/// The presence frames among `frames`.
fn presences(frames: &[String]) -> Vec<Value> {
    sent(frames)
        .into_iter()
        .filter(|frame| frame["type"] == "presence")
        .collect()
}

#[test]
fn presence_over_the_limit_is_refused_locally() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let limit = protocol::live::MAX_PRESENCE_BYTES;
    assert_eq!(
        client.presence("x".repeat(limit + 1)).unwrap_err(),
        LocalError::TooLarge
    );
    let frame = client.presence("x".repeat(limit)).unwrap().unwrap();
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["type"], "presence");
    assert_eq!(frame["payload"].as_str().unwrap().len(), limit);
    // A refused note is not kept either: nothing waits to be sent.
    let mut offline: LiveClient<StandIn> = LiveClient::new(config());
    assert_eq!(
        offline.presence("y".repeat(limit + 1)).unwrap_err(),
        LocalError::TooLarge
    );
    let mut frames = offline.connected(0);
    let mut other_doc = StandIn::new("b");
    offline.receive(&mut other_doc, &joined(2), 0).unwrap();
    let step = offline
        .receive(&mut other_doc, &empty_catchup(), 0)
        .unwrap();
    frames.extend(step.send);
    if offline.phase() == Phase::LoadingBase {
        frames.extend(offline.base_ready(&mut other_doc, 0).unwrap().send);
    }
    assert_eq!(offline.phase(), Phase::Live);
    assert!(presences(&frames).is_empty());
}

#[test]
fn presence_is_sent_after_reconnect_latest_only() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    assert!(client.presence("first".into()).unwrap().is_some());
    client.disconnected(10);
    assert_eq!(client.presence("second".into()).unwrap(), None);
    assert_eq!(client.presence("third".into()).unwrap(), None);
    let mut frames = client.connected(20);
    assert!(presences(&frames).is_empty(), "not sent before the join");
    let step = client.receive(&mut doc, &joined_kept(1), 20).unwrap();
    frames.extend(step.send);
    assert!(
        presences(&frames).is_empty(),
        "not sent before the catch-up"
    );
    let step = client.receive(&mut doc, &catchup(0, 0, 0), 20).unwrap();
    assert_eq!(client.phase(), Phase::Live);
    frames.extend(step.send);
    let notes = presences(&frames);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0]["payload"], "third");
    // Sent once: later ticks do not repeat it.
    assert!(presences(&client.tick(30)).is_empty());
    // A note is not a change: nothing waits for the server.
    assert_eq!(client.pending(), 0);
    assert_eq!(client.unsent(), 0);
}

#[test]
fn presence_from_others_becomes_an_event() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let shown_before = doc.lines();
    let frame = json!({ "type": "presence", "participant": 2, "payload": "B2" }).to_string();
    let step = client.receive(&mut doc, &frame, 5).unwrap();
    assert_eq!(
        step.events,
        vec![Event::Presence {
            participant: ParticipantNo(2),
            payload: Some("B2".into()),
        }]
    );
    assert!(step.send.is_empty());
    let frame = json!({ "type": "presence", "participant": 2, "payload": null }).to_string();
    let step = client.receive(&mut doc, &frame, 6).unwrap();
    assert_eq!(
        step.events,
        vec![Event::Presence {
            participant: ParticipantNo(2),
            payload: None,
        }]
    );
    assert_eq!(doc.lines(), shown_before);
    assert_eq!(client.agreed_seq(), Seq(0));

    let frame = json!({ "type": "returning", "participant": 3 }).to_string();
    let step = client.receive(&mut doc, &frame, 7).unwrap();
    assert_eq!(
        step.events,
        vec![Event::Returning {
            participant: ParticipantNo(3)
        }]
    );
    let frame = json!({
        "type": "saved", "revision": "abc", "through": 4, "verified": true, "major": false
    })
    .to_string();
    let step = client.receive(&mut doc, &frame, 8).unwrap();
    assert_eq!(
        step.events,
        vec![Event::Saved {
            revision: "abc".into(),
            through: Seq(4),
            verified: true,
            major: false,
        }]
    );
    assert_eq!(client.phase(), Phase::Live);
    let frame = json!({ "type": "build_refused", "build": "desktop" }).to_string();
    let step = client.receive(&mut doc, &frame, 9).unwrap();
    assert_eq!(step.events, vec![Event::BuildRefused]);
    assert_eq!(client.phase(), Phase::Closed);
}

#[test]
fn the_named_engine_is_sent_and_a_mismatch_closes_the_client() {
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config()).with_engine("abc123");
    let join = client.connected(0);
    assert_eq!(sent(&join)[0]["engine"], "abc123");
    let frame = json!({ "type": "engine_mismatch", "room_engine": "def456" }).to_string();
    let step = client.receive(&mut doc, &frame, 1).unwrap();
    assert_eq!(
        step.events,
        vec![Event::EngineMismatch {
            room_engine: "def456".into()
        }]
    );
    assert_eq!(client.phase(), Phase::Closed);
    assert!(client.connected(2).is_empty());
}

#[test]
fn a_client_with_no_engine_leaves_the_field_out() {
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    assert!(sent(&client.connected(0))[0].get("engine").is_none());
}
#[test]
fn presence_is_never_sent_while_not_live() {
    let mut doc = StandIn::new("a");
    let mut client: LiveClient<StandIn> = LiveClient::new(config());
    assert_eq!(client.presence("offline".into()).unwrap(), None);
    let join = client.connected(0);
    assert!(presences(&join).is_empty());
    assert_eq!(client.presence("joining".into()).unwrap(), None);
    let step = client.receive(&mut doc, &joined(1), 0).unwrap();
    assert!(presences(&step.send).is_empty());
    let step = client.receive(&mut doc, &catchup(0, 0, 2), 0).unwrap();
    assert!(presences(&step.send).is_empty());
    let step = client.base_ready(&mut doc, 0).unwrap();
    assert!(presences(&step.send).is_empty());
    assert_eq!(client.phase(), Phase::CatchingUp);
    assert_eq!(client.presence("catching up".into()).unwrap(), None);
    assert!(presences(&client.tick(70_000)).is_empty());
    let sender = other(9);
    let step = client
        .receive(
            &mut doc,
            &entry(1, 2, sender, 1, 0, &insert(LiveId(2, 0), "x")),
            1,
        )
        .unwrap();
    assert!(presences(&step.send).is_empty());
    let step = client
        .receive(
            &mut doc,
            &entry(2, 2, sender, 2, 1, &set(LiveId(2, 0), "y")),
            2,
        )
        .unwrap();
    assert_eq!(client.phase(), Phase::Live);
    let notes = presences(&step.send);
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["payload"], "catching up");
    // Once closed, nothing is sent or kept.
    client.leave();
    assert_eq!(client.presence("closed".into()).unwrap(), None);
}

#[test]
fn people_event_debug_hides_names() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let frame = json!({
        "type": "people",
        "people": [{
            "participant": 2,
            "client": other(2),
            "user": "00000000-0000-0000-0000-00005e471ae1",
            "name": "Sentinel Name 7",
            "can_edit": true,
            "connected": true,
        }],
    })
    .to_string();
    let step = client.receive(&mut doc, &frame, 5).unwrap();
    assert_eq!(step.events.len(), 1);
    let shown = format!("{:?} {:#?}", step.events, step);
    assert!(!shown.contains("Sentinel Name 7"), "{shown}");
    assert!(!shown.contains("5e471ae1"), "{shown}");
    assert!(shown.contains("People"), "{shown}");

    // A presence note is opaque too.
    let frame = json!({ "type": "presence", "participant": 2, "payload": "sentinel-payload-7" })
        .to_string();
    let step = client.receive(&mut doc, &frame, 6).unwrap();
    let shown = format!("{:?}", step.events);
    assert!(!shown.contains("sentinel-payload-7"), "{shown}");
    assert!(shown.contains("Presence"), "{shown}");

    // Frames to send are opaque in a step's Debug: an entry and a presence note.
    let id = client.new_ids(1).unwrap();
    let mut step = client
        .local(
            &mut doc,
            insert(id, "sentinel-payload-7"),
            Mode::ShowAtOnce,
            7,
        )
        .unwrap();
    assert_eq!(step.send.len(), 1);
    step.send.push(
        client
            .presence("sentinel-payload-7".into())
            .unwrap()
            .unwrap(),
    );
    let shown = format!("{step:?} {step:#?}");
    assert!(!shown.contains("sentinel-payload-7"), "{shown}");
    assert!(shown.contains("bytes"), "{shown}");

    // A change that did nothing keeps the editor's reason out of Debug.
    let applied = Event::Applied {
        seq: Seq(3),
        own: false,
        effect: Effect::NoEffect {
            reason: "Sentinel Name 7 typed sentinel-payload-7".into(),
        },
    };
    let shown = format!(
        "{applied:?} {:?}",
        Step {
            send: Vec::new(),
            events: vec![applied.clone()],
        }
    );
    assert!(!shown.contains("sentinel-payload-7"), "{shown}");
    assert!(!shown.contains("Sentinel Name 7"), "{shown}");
    assert!(shown.contains("NoEffect"), "{shown}");
}

#[test]
fn malformed_error_does_not_echo_frame_content() {
    use collab_live::client::MalformedKind;
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let cases = [
        (
            "{\"type\":\"refused\",\"local\":1,\"reason\":{\"sentinel-payload-7\":1}}".to_owned(),
            MalformedKind::WrongType,
        ),
        (
            "{\"type\":\"sentinel-payload-7\"}".to_owned(),
            MalformedKind::UnknownType,
        ),
        (
            "{\"type\":\"access\"}".to_owned(),
            MalformedKind::MissingField,
        ),
        (
            "{\"type\":\"presence\",\"participant\":\"sentinel-payload-7\",\"payload\":null}"
                .to_owned(),
            MalformedKind::WrongType,
        ),
        (
            "sentinel-payload-7 not json".to_owned(),
            MalformedKind::Syntax,
        ),
        (
            format!(
                "{{\"type\":\"presence\",\"participant\":2,\"payload\":\"{}sentinel-payload-7\"}}",
                "x".repeat(collab_live::client::MAX_FRAME_BYTES)
            ),
            MalformedKind::TooLarge,
        ),
    ];
    for (frame, kind) in cases {
        let error = client.receive(&mut doc, &frame, 5).unwrap_err();
        let shown = format!("{error:?} {error}");
        assert!(!shown.contains("sentinel-payload-7"), "{shown}");
        match error {
            ClientError::Malformed { kind: got, .. } => assert_eq!(got, kind, "{frame:.80}"),
            other => panic!("expected malformed, got {other:?}"),
        }
    }
    let error = client
        .receive(&mut doc, "{\n  \"type\": 7\n}", 5)
        .unwrap_err();
    assert!(
        matches!(error, ClientError::Malformed { line, .. } if line >= 2),
        "{error:?}"
    );
}

/// The server's socket takes client frames up to `MAX_CLIENT_FRAME_BYTES`. A change within the
/// payload limit whose frame would be longer, because JSON escapes its characters, is refused
/// before it is shown or queued, so it is never resent in a loop.
#[test]
fn change_whose_frame_the_server_would_drop_is_refused() {
    use protocol::live::{MAX_CLIENT_FRAME_BYTES, MAX_PAYLOAD_BYTES};
    assert_eq!(MAX_CLIENT_FRAME_BYTES, 1024 * 1024);
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    // 256 KiB of a control character: each is written as six bytes, `\u0001`.
    let escaped = "\u{1}".repeat(MAX_PAYLOAD_BYTES);
    assert_eq!(
        client
            .local(&mut doc, escaped, Mode::ShowAtOnce, 10)
            .unwrap_err(),
        LocalError::TooLarge
    );
    assert_eq!(client.pending(), 0);
    assert_eq!(client.unsent(), 0);
    assert!(doc.lines().is_empty());
    assert!(entries(&client.tick(70_000)).is_empty());
    // A quote is written as two bytes, so the same length still fits.
    let quotes = "\"".repeat(MAX_PAYLOAD_BYTES);
    let step = client
        .local(&mut doc, quotes, Mode::WaitForServer, 20)
        .unwrap();
    assert_eq!(step.send.len(), 1);
    assert!(step.send[0].len() <= MAX_CLIENT_FRAME_BYTES);
    assert_eq!(client.pending(), 1);
}

#[test]
fn oversized_presence_from_the_server_is_dropped() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let limit = protocol::live::MAX_PRESENCE_BYTES;
    let frame = json!({ "type": "presence", "participant": 2, "payload": "x".repeat(limit + 1) })
        .to_string();
    let step = client.receive(&mut doc, &frame, 5).unwrap();
    assert!(step.events.is_empty(), "{:?}", step.events);
    assert_eq!(client.phase(), Phase::Live);
    let frame =
        json!({ "type": "presence", "participant": 2, "payload": "x".repeat(limit) }).to_string();
    let step = client.receive(&mut doc, &frame, 6).unwrap();
    assert_eq!(step.events.len(), 1);
}

/// The server names a stored revision by its id; anything longer than an id is dropped.
#[test]
fn saved_notice_with_an_oversized_revision_is_dropped() {
    let mut doc = StandIn::new("a");
    let mut client = live(&mut doc, 1);
    let saved = |revision: String| {
        json!({ "type": "saved", "revision": revision, "through": 1, "verified": true, "major": false })
            .to_string()
    };
    let step = client
        .receive(&mut doc, &saved("r".repeat(129)), 5)
        .unwrap();
    assert!(step.events.is_empty(), "{:?}", step.events);
    assert_eq!(client.phase(), Phase::Live);
    let step = client
        .receive(&mut doc, &saved("r".repeat(128)), 6)
        .unwrap();
    assert_eq!(step.events.len(), 1);
}

/// Records the rank and `seen` of every entry it applies.
struct RankSeen(Vec<(Option<u32>, Seq)>);

impl LiveEditor for RankSeen {
    type Snapshot = Vec<(Option<u32>, Seq)>;

    fn snapshot(&self) -> Self::Snapshot {
        self.0.clone()
    }

    fn restore(&mut self, snapshot: &Self::Snapshot) {
        self.0.clone_from(snapshot);
    }

    fn apply(&mut self, entry: &EntryView<'_>) -> Result<Outcome, Crash> {
        self.0.push((entry.rank, entry.seen));
        Ok(Outcome {
            effect: Effect::Applied,
            read_stamp: entry.rank.is_none(),
        })
    }
}

fn ranked_entry(seq: u64, participant: u32, client: ClientId, seen: u64, rank: u32) -> String {
    let mut frame: Value =
        serde_json::from_str(&entry(seq, participant, client, 1, seen, "x")).unwrap();
    frame["entry"]["rank"] = json!(rank);
    frame.to_string()
}

#[test]
fn entry_view_carries_rank_and_seen() {
    let mut doc = RankSeen(Vec::new());
    let mut client = live(&mut doc, 4);
    client
        .receive(&mut doc, &ranked_entry(1, 2, other(2), 0, 1), 10)
        .unwrap();
    let mut second: Value = serde_json::from_str(&ranked_entry(2, 3, other(3), 1, 3)).unwrap();
    second["entry"]["local"] = json!(1);
    client.receive(&mut doc, &second.to_string(), 11).unwrap();
    assert_eq!(doc.0, vec![(Some(1), Seq(0)), (Some(3), Seq(1))]);
}

#[test]
fn pending_entry_has_no_rank() {
    let mut doc = RankSeen(Vec::new());
    let mut client = live(&mut doc, 1);
    client
        .local(&mut doc, "mine".to_owned(), Mode::ShowAtOnce, 10)
        .unwrap();
    assert_eq!(doc.0, vec![(None, Seq(0))]);
}

#[test]
fn missing_rank_falls_back_to_participant() {
    let mut doc = RankSeen(Vec::new());
    let mut client = live(&mut doc, 4);
    client
        .receive(&mut doc, &entry(1, 2, other(2), 1, 0, "x"), 10)
        .unwrap();
    assert_eq!(doc.0, vec![(Some(2), Seq(0))]);
}
