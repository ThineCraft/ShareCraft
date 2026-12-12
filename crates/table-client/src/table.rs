//! The table's rules as plain Rust: which request each part of the page is waiting for, where
//! each answer goes, and the two conversions the page asks for. `lib.rs` only passes JSON text in
//! and out.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use table_core::{
    BoundValue, ColumnKind, Condition, Draft, MAX_RELATIVE_COUNT, bound_parses, condition,
    count_bounds, parse_bound, period_bounds,
};

use crate::protocol::{Config, Effect, Event, Request, Update};

/// The answer for an event that changed nothing.
const NOTHING: &str = r#"{"screen":null,"effects":[]}"#;
/// The reason given for a filter draft that cannot be read.
const UNREADABLE_DRAFT: &str = "The filter could not be read.";

/// The part of the page that sent a request. Its answer is routed back to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
    /// The view bar, its menus and the view editor.
    Views,
    /// The rows.
    Rows,
    /// The item panel.
    Panel,
}

/// An answer, routed to the session that sent its request.
#[derive(Clone, Debug, PartialEq)]
pub struct Routed {
    /// The number the request was sent under, so the session can tell its requests apart.
    pub number: u32,
    /// The session that asked.
    pub session: Session,
    /// The HTTP status, or 0 when the server could not be reached.
    pub status: u16,
    /// The answer's JSON body.
    pub body: Value,
}

/// The table between events.
#[derive(Debug)]
pub struct Table {
    config: Config,
    /// The number the next request is sent under. Numbers start at 1 and only go up.
    next_number: u32,
    /// The session that asked for each request still waiting for its answer.
    waiting: BTreeMap<u32, Session>,
    /// The effects queued for the update of the event being handled.
    effects: Vec<Effect>,
    /// Answers that arrived and have not been taken yet.
    routed: Vec<Routed>,
}

impl Table {
    /// A table for the list `config` describes.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            next_number: 1,
            waiting: BTreeMap::new(),
            effects: Vec::new(),
            routed: Vec::new(),
        }
    }

    /// A table for the list described by the JSON `text`.
    ///
    /// # Errors
    /// Returns the reason when `text` is not a valid configuration, including a `today` that is
    /// not a calendar date.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let config: Config = serde_json::from_str(text).map_err(|error| error.to_string())?;
        match parse_bound(&config.today) {
            Some(BoundValue::Date(_)) if bound_parses(&config.today) => Ok(Self::new(config)),
            _ => Err("today must be a calendar date, such as 2026-12-11.".to_owned()),
        }
    }

    /// The list and what this person may do with it.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Asks for `request` on behalf of `session` and returns its number. The `send` effect goes
    /// out with the update of the event being handled.
    pub fn send(&mut self, session: Session, request: Request, keepalive: bool) -> u32 {
        let number = self.next_number;
        self.next_number = self.next_number.saturating_add(1);
        self.waiting.insert(number, session);
        self.effects.push(Effect::Send {
            number,
            request: Box::new(request),
            keepalive,
        });
        number
    }

    /// Handles one event. An answer to a request that is not waiting changes nothing.
    pub fn handle(&mut self, event: Event) -> Update {
        self.route(event);
        Update {
            screen: None,
            effects: std::mem::take(&mut self.effects),
        }
    }

    /// Handles one event as JSON and returns the update as JSON. An event that cannot be read,
    /// or is not known, changes nothing. The queued requests leave only once the update has been
    /// written out, so a failed write cannot lose them.
    pub fn handle_text(&mut self, event: &str) -> String {
        let Ok(event) = serde_json::from_str::<Event>(event) else {
            return NOTHING.to_owned();
        };
        self.route(event);
        let update = Update {
            screen: None,
            effects: self.effects.clone(),
        };
        match serde_json::to_string(&update) {
            Ok(text) => {
                self.effects.clear();
                text
            }
            Err(_) => NOTHING.to_owned(),
        }
    }

    /// Routes an answer to the session that asked for it. Any other event changes nothing yet.
    fn route(&mut self, event: Event) {
        match event {
            Event::Answered {
                number,
                status,
                body,
            } => {
                if let Some(session) = self.waiting.remove(&number) {
                    self.routed.push(Routed {
                        number,
                        session,
                        status,
                        body,
                    });
                }
            }
        }
    }

    /// Takes the answers that have arrived since the last call, each with the session that asked.
    pub fn take_routed(&mut self) -> Vec<Routed> {
        std::mem::take(&mut self.routed)
    }
}

/// The condition a filter dialog's draft stands for, as JSON: `{"ok":true,"condition":...}` with
/// `null` for an empty draft, or `{"ok":false,"reason":...}` with a sentence to show beside the
/// dialog.
#[must_use]
pub fn filter_condition_text(kind: &str, draft: &str) -> String {
    let answer = match (
        serde_json::from_str::<ColumnKind>(kind),
        serde_json::from_str::<Draft>(draft),
    ) {
        (Ok(kind), Ok(draft)) => match condition(&kind, &draft) {
            Ok(found) => json!({ "ok": true, "condition": found }),
            Err(reason) => json!({ "ok": false, "reason": reason }),
        },
        _ => json!({ "ok": false, "reason": UNREADABLE_DRAFT }),
    };
    answer.to_string()
}

/// The first and last day of a relative date condition, both inclusive, as JSON
/// `{"first":...,"last":...}` written `YYYY-MM-DD`. Returns `null` for anything else.
#[must_use]
pub fn relative_days_text(condition: &str, today: &str) -> String {
    let Some(BoundValue::Date(today)) = parse_bound(today).filter(|_| bound_parses(today)) else {
        return "null".to_owned();
    };
    let bounds = match serde_json::from_str::<Condition>(condition) {
        Ok(Condition::Relative { period }) => Some(period_bounds(period, today)),
        Ok(Condition::RelativeCount {
            direction,
            count,
            unit,
        }) => (1..=MAX_RELATIVE_COUNT)
            .contains(&count)
            .then(|| count_bounds(direction, count, unit, today)),
        _ => None,
    };
    // Both bounds are days: the end is the day after the last, so it steps back one day.
    let days = bounds.and_then(|(first, end)| Some((first, end.yesterday().ok()?)));
    match days {
        Some((first, last)) => {
            json!({ "first": first.to_string(), "last": last.to_string() }).to_string()
        }
        None => "null".to_owned(),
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
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::{Routed, Session, Table, filter_condition_text, relative_days_text};
    use crate::protocol::{Event, Request, Update};

    const NOTHING: &str = r#"{"screen":null,"effects":[]}"#;

    fn table() -> Table {
        Table::from_json(
            &json!({
                "resolved": {
                    "id": Uuid::from_u128(1),
                    "version": 1,
                    "chain": [],
                    "root": {
                        "id": Uuid::from_u128(2),
                        "name": "Item",
                        "repeating": false,
                        "fields": [],
                        "groups": []
                    }
                },
                "can": { "add": true, "edit": true, "delete": false, "manage": false },
                "today": "2026-12-11"
            })
            .to_string(),
        )
        .unwrap()
    }

    fn answered(number: u32, status: u16, body: Value) -> Event {
        Event::Answered {
            number,
            status,
            body,
        }
    }

    #[test]
    fn an_unknown_event_changes_nothing() {
        let mut table = table();
        assert_eq!(table.handle_text("not json"), NOTHING);
        assert_eq!(table.handle_text(r#"{"event":"sold"}"#), NOTHING);
        assert_eq!(
            table.handle_text(r#"{"event":"answered","number":1}"#),
            NOTHING
        );
        assert!(table.take_routed().is_empty());
    }

    #[test]
    fn an_answer_is_used_once() {
        let mut table = table();
        let row = Uuid::from_u128(3);
        assert_eq!(table.send(Session::Views, Request::LoadViews, false), 1);
        assert_eq!(
            table.send(Session::Panel, Request::GetRow { id: row }, true),
            2
        );

        // The requests sent so far go out with the update of the next event.
        let update = table.handle(answered(2, 200, json!({ "id": row })));
        assert_eq!(update.effects.len(), 2);
        assert_eq!(
            table.take_routed(),
            vec![Routed {
                number: 2,
                session: Session::Panel,
                status: 200,
                body: json!({ "id": row }),
            }]
        );

        // The same number again, a number never sent, and an answer for a request that
        // already got its answer change nothing.
        assert_eq!(table.handle(answered(2, 200, json!({}))), Update::default());
        assert_eq!(table.handle(answered(9, 200, json!({}))), Update::default());
        assert!(table.take_routed().is_empty());
    }

    #[test]
    fn an_answer_goes_to_the_session_that_asked() {
        let mut table = table();
        table.send(Session::Views, Request::LoadViews, false);
        table.send(Session::Rows, Request::LoadViews, false);
        table.handle(answered(2, 0, Value::Null));
        table.handle(answered(1, 200, json!([])));
        assert_eq!(
            table.take_routed(),
            vec![
                Routed {
                    number: 2,
                    session: Session::Rows,
                    status: 0,
                    body: Value::Null,
                },
                Routed {
                    number: 1,
                    session: Session::Views,
                    status: 200,
                    body: json!([]),
                },
            ]
        );
    }

    #[test]
    fn two_requests_from_one_session_keep_their_numbers() {
        let mut table = table();
        let first = table.send(
            Session::Panel,
            Request::GetRow {
                id: Uuid::from_u128(4),
            },
            false,
        );
        let second = table.send(
            Session::Panel,
            Request::GetRow {
                id: Uuid::from_u128(5),
            },
            false,
        );
        assert_eq!((first, second), (1, 2));
        // Answered in reverse order: each answer still names the request it answers.
        table.handle(answered(2, 200, json!({ "answer": "second" })));
        table.handle(answered(1, 200, json!({ "answer": "first" })));
        let routed = table.take_routed();
        assert_eq!(
            routed
                .iter()
                .map(|r| (r.number, r.body.clone()))
                .collect::<Vec<_>>(),
            vec![
                (2, json!({ "answer": "second" })),
                (1, json!({ "answer": "first" })),
            ]
        );
        assert!(routed.iter().all(|r| r.session == Session::Panel));
    }

    #[test]
    fn an_answer_without_a_body_is_still_used() {
        let mut table = table();
        table.send(Session::Rows, Request::LoadViews, false);
        table.handle_text(r#"{"event":"answered","number":1,"status":204}"#);
        assert_eq!(
            table.take_routed(),
            vec![Routed {
                number: 1,
                session: Session::Rows,
                status: 204,
                body: Value::Null,
            }]
        );
    }

    #[test]
    fn a_bad_configuration_is_an_error() {
        assert!(Table::from_json("{}").is_err());
    }

    #[test]
    fn a_configuration_whose_today_is_not_a_date_is_an_error() {
        let config = |today: &str| {
            json!({
                "resolved": {
                    "id": Uuid::from_u128(1),
                    "version": 1,
                    "chain": [],
                    "root": {
                        "id": Uuid::from_u128(2),
                        "name": "Item",
                        "repeating": false,
                        "fields": [],
                        "groups": []
                    }
                },
                "can": { "add": true, "edit": true, "delete": false, "manage": false },
                "today": today
            })
            .to_string()
        };
        assert!(Table::from_json(&config("2026-12-11")).is_ok());
        assert!(Table::from_json(&config("11/12/2026")).is_err());
        assert!(Table::from_json(&config("2026-02-30")).is_err());
    }

    #[test]
    fn relative_days_are_inclusive() {
        assert_eq!(
            relative_days_text(
                r#"{"op":"relative_count","direction":"last","count":3,"unit":"month"}"#,
                "2026-12-11"
            ),
            r#"{"first":"2026-09-01","last":"2026-12-11"}"#
        );
        assert_eq!(
            relative_days_text(r#"{"op":"relative","period":"today"}"#, "2026-12-11"),
            r#"{"first":"2026-12-11","last":"2026-12-11"}"#
        );
        assert_eq!(
            relative_days_text(r#"{"op":"relative","period":"last_week"}"#, "2026-12-11"),
            r#"{"first":"2026-11-30","last":"2026-12-06"}"#
        );
        assert_eq!(
            relative_days_text(r#"{"op":"is","value":true}"#, "2026-12-11"),
            "null"
        );
        assert_eq!(
            relative_days_text(r#"{"op":"relative","period":"today"}"#, "11/12/2026"),
            "null"
        );
        assert_eq!(relative_days_text("nonsense", "2026-12-11"), "null");
        // A count is from 1 to 999, as the server and the dialog require.
        for count in [0, 1000] {
            let condition = format!(
                r#"{{"op":"relative_count","direction":"last","count":{count},"unit":"month"}}"#
            );
            assert_eq!(
                relative_days_text(&condition, "2026-12-11"),
                "null",
                "{count}"
            );
        }
    }

    #[test]
    fn a_filter_draft_becomes_a_condition_or_a_reason() {
        let text = r#"{"kind":"text","multiline":false,"max_length":255}"#;
        assert_eq!(
            filter_condition_text(text, r#"{"kind":"contains","text":"urgent"}"#),
            r#"{"condition":{"op":"contains","text":"urgent"},"ok":true}"#
        );
        assert_eq!(
            filter_condition_text(text, r#"{"kind":"contains","text":""}"#),
            r#"{"condition":null,"ok":true}"#
        );
        assert_eq!(
            filter_condition_text(text, r#"{"kind":"is","value":true}"#),
            r#"{"ok":false,"reason":"This filter does not suit this column."}"#
        );
        assert_eq!(
            filter_condition_text("nonsense", r#"{"kind":"contains","text":""}"#),
            r#"{"ok":false,"reason":"The filter could not be read."}"#
        );
    }
}
