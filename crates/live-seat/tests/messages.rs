//! The page messages: parsing, bounds and what reaches the page.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use live_seat::{
    LiveEditorMsg, LiveMsgError, LivePageMsg, MAX_BASE_BYTES, MAX_DOCUMENT_ID_CHARS,
    MAX_NAME_CHARS, MAX_PEOPLE, MAX_SESSION_DATA_BYTES, PageBase, PageBinaries, accepts_message,
    check_base_sizes, is_live_type, parse_page_msg,
};
use serde_json::{Value as Json, json};

const PREFIX: &str = "pdfcraft";

fn parse(value: Json) -> Result<Option<LivePageMsg>, LiveMsgError> {
    parse_page_msg(PREFIX, &value, PageBinaries::default())
}

#[test]
fn live_messages_parse_and_bound_their_fields() {
    let start = parse(json!({"type":"pdfcraft:live-start","document":"doc-1","format":"pdfcraft/1","canEdit":true})).unwrap();
    assert!(
        matches!(start, Some(LivePageMsg::Start { ref document, ref format, can_edit: true }) if document == "doc-1" && format == "pdfcraft/1")
    );
    let long = "d".repeat(MAX_DOCUMENT_ID_CHARS + 1);
    assert!(parse(json!({"type":"pdfcraft:live-start","document":long,"format":"pdfcraft/1","canEdit":true})).is_err());
    assert!(parse(json!({"type":"pdfcraft:live-start","document":"../x","format":"pdfcraft/1","canEdit":true})).is_err());
    assert!(parse(json!({"type":"pdfcraft:live-start","document":"doc-1","format":"pdfcraft/1","canEdit":"yes"})).is_err());
    assert!(matches!(
        parse(json!({"type":"pdfcraft:live-open"})),
        Ok(Some(LivePageMsg::Open))
    ));
    assert!(matches!(
        parse(json!({"type":"pdfcraft:live-closed"})),
        Ok(Some(LivePageMsg::Closed))
    ));
    assert!(matches!(
        parse(json!({"type":"pdfcraft:live-tick"})),
        Ok(Some(LivePageMsg::Tick))
    ));
    assert!(matches!(
        parse(json!({"type":"pdfcraft:live-stop"})),
        Ok(Some(LivePageMsg::Stop))
    ));

    let person =
        json!({"participant":2,"name":"Ann","initials":"A","colour":"#336699","connected":true});
    let people = parse(json!({"type":"pdfcraft:live-people","people":[person]})).unwrap();
    assert!(
        matches!(people, Some(LivePageMsg::People(ref list)) if list.len() == 1 && list[0].participant == 2 && list[0].connected)
    );
    let long_name = json!({"participant":2,"name":"n".repeat(MAX_NAME_CHARS + 1),"initials":"A","colour":"#336699","connected":true});
    assert!(parse(json!({"type":"pdfcraft:live-people","people":[long_name]})).is_err());
    let debug = format!("{people:?}");
    assert!(
        !debug.contains("Ann"),
        "a person's name is kept out of Debug: {debug}"
    );
}

#[test]
fn base_fields_are_bounded() {
    let with_bytes = || PageBinaries {
        bytes: Some(vec![1, 2]),
        session_data: None,
    };
    let base = parse_page_msg(
        PREFIX,
        &json!({"type":"pdfcraft:live-base","revision":"r1","at":3}),
        with_bytes(),
    )
    .unwrap();
    assert!(
        matches!(base, Some(LivePageMsg::Base(PageBase { at: 3, ref revision, ref bytes, session_data: None, stamp: None })) if revision.as_deref() == Some("r1") && bytes == &[1, 2])
    );
    assert!(
        parse_page_msg(
            PREFIX,
            &json!({"type":"pdfcraft:live-base","revision":null,"at":-1}),
            with_bytes()
        )
        .is_err()
    );
    assert!(
        parse_page_msg(
            PREFIX,
            &json!({"type":"pdfcraft:live-base","revision":null,"at":1.5}),
            with_bytes()
        )
        .is_err()
    );
    assert!(
        parse(json!({"type":"pdfcraft:live-base","revision":null,"at":0})).is_err(),
        "a base carries its file bytes"
    );
    let checkpoint = || PageBinaries {
        bytes: Some(vec![1]),
        session_data: Some(vec![2]),
    };
    assert!(
        parse_page_msg(
            PREFIX,
            &json!({"type":"pdfcraft:live-base","revision":"r2","at":4}),
            checkpoint()
        )
        .is_err(),
        "session data needs the checkpoint's stamp"
    );
    let stamped = parse_page_msg(
        PREFIX,
        &json!({"type":"pdfcraft:live-base","revision":"r2","at":4,"stamp":{"atMs":5,"seed":6}}),
        checkpoint(),
    )
    .unwrap();
    assert!(matches!(
        stamped,
        Some(LivePageMsg::Base(PageBase {
            stamp: Some((5, 6)),
            ..
        }))
    ));
    let no_data = PageBinaries {
        bytes: Some(vec![1]),
        session_data: None,
    };
    assert!(
        parse_page_msg(PREFIX, &json!({"type":"pdfcraft:live-base","revision":"r2","at":4,"stamp":{"atMs":5,"seed":6}}), no_data).is_err(),
        "a stamp without its session data is refused"
    );
    let empty = PageBinaries {
        bytes: Some(vec![1]),
        session_data: Some(Vec::new()),
    };
    let file = parse_page_msg(
        PREFIX,
        &json!({"type":"pdfcraft:live-base","revision":"r3","at":0}),
        empty,
    )
    .unwrap();
    assert!(
        matches!(
            file,
            Some(LivePageMsg::Base(PageBase {
                session_data: None,
                stamp: None,
                ..
            }))
        ),
        "empty session data is a re-stored file"
    );
    assert!(check_base_sizes(MAX_BASE_BYTES as f64, Some(MAX_SESSION_DATA_BYTES as f64)).is_ok());
    assert!(
        check_base_sizes(MAX_BASE_BYTES as f64 + 1.0, None).is_err(),
        "a base file over 512 MiB is refused before it is copied"
    );
    assert!(
        check_base_sizes(1.0, Some(MAX_SESSION_DATA_BYTES as f64 + 1.0)).is_err(),
        "session data over 8 MiB is refused"
    );
}

#[test]
fn frames_over_the_clients_limit_are_refused() {
    let big = "x".repeat((1 << 20) + 1);
    assert!(matches!(
        parse(json!({"type":"pdfcraft:live-frame","frame":big})),
        Ok(Some(LivePageMsg::Frame(_)))
    ));
    let at_limit = "x".repeat(2 << 20);
    assert!(matches!(
        parse(json!({"type":"pdfcraft:live-frame","frame":at_limit})),
        Ok(Some(LivePageMsg::Frame(_)))
    ));
    let over = "x".repeat((2 << 20) + 1);
    assert!(matches!(
        parse(json!({"type":"pdfcraft:live-frame","frame":over})),
        Err(LiveMsgError::TooLarge(_))
    ));
    assert!(parse(json!({"type":"pdfcraft:live-frame","frame":7})).is_err());
}

#[test]
fn unknown_live_messages_are_ignored() {
    assert!(matches!(
        parse(json!({"type":"pdfcraft:live-dance"})),
        Ok(None)
    ));
    assert!(
        matches!(
            parse(json!({"type":"pdfcraft:open","name":"a.pdf"})),
            Ok(None)
        ),
        "the file contract is not a live message"
    );
    assert!(matches!(
        parse(json!({"kind":"pdfcraft:live-tick"})),
        Ok(None)
    ));
    assert!(matches!(parse(json!({"type":7})), Ok(None)));
    assert!(matches!(parse(json!("pdfcraft:live-tick")), Ok(None)));
    assert!(is_live_type(PREFIX, "pdfcraft:live-tick") && !is_live_type(PREFIX, "pdfcraft:open"));
}

#[test]
fn prefix_is_a_parameter() {
    let frame = json!({"type":"pdfcraft:live-frame","frame":"{}"});
    assert!(matches!(
        parse_page_msg("pdfcraft", &frame, PageBinaries::default()),
        Ok(Some(LivePageMsg::Frame(_)))
    ));
    assert!(
        matches!(
            parse_page_msg("gridcraft", &frame, PageBinaries::default()),
            Ok(None)
        ),
        "another editor's message is not heard"
    );
    assert!(!is_live_type("gridcraft", "pdfcraft:live-frame"));
    let state = LiveEditorMsg::State {
        phase: "live",
        waiting: 0,
        can_edit: true,
    };
    assert_eq!(state.kind("pdfcraft"), "pdfcraft:live-state");
    assert_eq!(state.kind("gridcraft"), "gridcraft:live-state");
}

#[test]
fn people_lists_over_256_are_refused() {
    let person = |n: usize| json!({"participant":n,"name":"P","initials":"P","colour":"#000000","connected":false});
    let full: Vec<Json> = (0..MAX_PEOPLE).map(person).collect();
    assert!(
        matches!(parse(json!({"type":"pdfcraft:live-people","people":full})), Ok(Some(LivePageMsg::People(ref list))) if list.len() == MAX_PEOPLE)
    );
    let over: Vec<Json> = (0..=MAX_PEOPLE).map(person).collect();
    assert!(matches!(
        parse(json!({"type":"pdfcraft:live-people","people":over})),
        Err(LiveMsgError::TooLarge(_))
    ));
}

#[test]
fn editor_messages_carry_fields_and_binaries_apart() {
    let checkpoint = LiveEditorMsg::Checkpoint {
        ticket: "t1".into(),
        at: 4,
        base: Some("r1".into()),
        bytes: vec![1, 2, 3],
        session_data: vec![9],
        sha256: "ab".into(),
    };
    assert_eq!(checkpoint.kind(PREFIX), "pdfcraft:live-checkpoint");
    assert_eq!(
        checkpoint.fields(),
        json!({"ticket":"t1","at":4,"base":"r1","sha256":"ab"})
    );
    let names: Vec<&str> = checkpoint
        .binaries()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["bytes", "sessionData"]);
    let hash = LiveEditorMsg::Hash {
        ticket: "t2".into(),
        at: 4,
        sha256: "ab".into(),
        session_sha256: "cd".into(),
    };
    assert_eq!(
        hash.fields(),
        json!({"ticket":"t2","at":4,"sha256":"ab","sessionSha256":"cd"})
    );
    assert!(hash.binaries().is_empty());
    let notice = LiveEditorMsg::Notice(json!({"kind":"read_only","read_only":true}));
    assert_eq!(
        notice.fields(),
        json!({"notice":{"kind":"read_only","read_only":true}})
    );
}

#[test]
fn seat_debug_hides_payloads() {
    let frame = LiveEditorMsg::Send(r#"{"payload":"secret-text-42"}"#.into());
    let page = LivePageMsg::Frame(r#"{"payload":"secret-text-42"}"#.into());
    let checkpoint = LiveEditorMsg::Checkpoint {
        ticket: "t".into(),
        at: 1,
        base: None,
        bytes: b"secret-text-42".to_vec(),
        session_data: Vec::new(),
        sha256: String::new(),
    };
    let notice = LiveEditorMsg::Notice(json!({"kind":"not_applied","kept_text":"secret-text-42"}));
    for shown in [
        format!("{frame:?}"),
        format!("{page:?}"),
        format!("{checkpoint:?}"),
        format!("{notice:?}"),
    ] {
        assert!(!shown.contains("secret"), "{shown}");
    }
}

#[test]
fn only_the_parent_on_this_origin_is_heard() {
    assert!(accepts_message(
        "https://share.example",
        "https://share.example",
        true
    ));
    assert!(!accepts_message(
        "https://share.example",
        "https://share.example",
        false
    ));
    assert!(!accepts_message(
        "https://evil.example",
        "https://share.example",
        true
    ));
}
