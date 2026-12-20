//! The table's rules as plain Rust: which request each part of the page is waiting for, where
//! each event and answer goes, and the two conversions the page asks for. `lib.rs` only passes
//! JSON text in and out.

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use table_core::{
    BoundValue, ColumnKind, Condition, Draft, MAX_RELATIVE_COUNT, ResolvedType, bound_parses,
    condition, count_bounds, from_json, parse_bound, period_bounds, read_tagged,
};
use uuid::Uuid;

use crate::panel::PanelSession;
use crate::protocol::{Config, Effect, Event, LoadState, Question, Request, Screen};
use crate::rows::RowSession;
use crate::views::{Reload, Turn, ViewSession};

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

/// What the sessions want done: the effects for the page, and who waits for which answer.
#[derive(Debug, Default)]
pub struct Outbox {
    /// The number of the last request. Numbers start at 1 and only go up.
    last_number: u32,
    /// The session that asked for each request still waiting for its answer.
    waiting: Vec<(u32, Session)>,
    /// The effects queued for the update of the event being handled.
    pub effects: Vec<Effect>,
    /// The list's type as the server now has it, after a save was refused because the type changed.
    /// The table takes it as its own once the event is handled.
    pub(crate) new_type: Option<Value>,
}

impl Outbox {
    /// Asks for `request` on behalf of `session` and returns its number, which comes back with the
    /// answer. The `send` effect goes out with the update of the event being handled.
    pub fn send(&mut self, session: Session, request: Request, keepalive: bool) -> u32 {
        self.last_number = self.last_number.saturating_add(1);
        let number = self.last_number;
        self.waiting.push((number, session));
        self.effects.push(Effect::Send {
            number,
            request: Box::new(request),
            keepalive,
        });
        number
    }

    /// The number of the last request sent, or 0 before the first.
    pub(crate) fn last_number(&self) -> u32 {
        self.last_number
    }

    /// The session waiting for the answer to request `number`, which is then used up.
    fn answered(&mut self, number: u32) -> Option<Session> {
        let at = self.waiting.iter().position(|(sent, _)| *sent == number)?;
        Some(self.waiting.swap_remove(at).1)
    }
}

/// The table between events.
#[derive(Debug)]
pub struct Table {
    config: Config,
    out: Outbox,
    views: ViewSession,
    rows: RowSession,
    panel: PanelSession,
    /// The screen the page last drew, as JSON. Empty before the first.
    drawn: String,
}

impl Table {
    /// A table for the list `config` describes.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            out: Outbox::default(),
            views: ViewSession::new(),
            rows: RowSession::new(),
            panel: PanelSession::new(),
            drawn: String::new(),
        }
    }

    /// A table for the list described by the JSON `text`.
    ///
    /// # Errors
    /// Returns the reason when `text` is not a valid configuration, including a `today` that is
    /// not a calendar date.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let config: Config = read(text).map_err(|error| error.to_string())?;
        match parse_bound(&config.today) {
            Some(BoundValue::Date(_)) if bound_parses(&config.today) => Ok(Self::new(config)),
            _ => Err("today must be a calendar date, such as 2026-12-11.".to_owned()),
        }
    }

    /// Handles one event as JSON and returns the update as JSON. An event that cannot be read, or
    /// is not known, and an answer to a request that is not waiting change nothing. The screen is
    /// sent when it differs from the one last sent. The queued effects leave only once the update
    /// has been written out, so a failed write cannot lose them.
    pub fn handle_text(&mut self, event: &str) -> String {
        let Ok(event) = read::<Value>(event) else {
            return NOTHING.to_owned();
        };
        let new_id = event
            .get("new_id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse().ok());
        let Ok(event) = read_tagged(event, "event") else {
            return NOTHING.to_owned();
        };
        self.route(event, new_id);
        let views = self.views.screen(&self.config);
        let current = (views.state == LoadState::Ready).then_some(&views.current);
        let rows = self.rows.screen(current, views.state, &self.config);
        let screen = Screen {
            views,
            rows,
            panel: self.panel.screen(&self.config),
        };
        // The screens are compared as they are written, because comparing and copying every type
        // in them takes much more room in the WebAssembly.
        let (Ok(screen), Ok(effects)) = (
            serde_json::to_string(&screen),
            serde_json::to_string(&self.out.effects),
        ) else {
            return NOTHING.to_owned();
        };
        self.out.effects.clear();
        let changed = if screen == self.drawn {
            "null"
        } else {
            &screen
        };
        let update = format!(r#"{{"screen":{changed},"effects":{effects}}}"#);
        self.drawn = screen;
        update
    }

    /// Passes an answer to the session that asked for it, and any other event to the session it
    /// is for. Then the rows follow what the event did to the open view.
    fn route(&mut self, event: Event, new_id: Option<Uuid>) {
        let mut turn = Turn::new(&self.config, &mut self.out, new_id);
        let session = match &event {
            Event::Answered { number, .. } => match turn.out.answered(*number) {
                Some(session) => session,
                None => return,
            },
            Event::GoToPage { .. }
            | Event::ToggleDetails { .. }
            | Event::StartCell { .. }
            | Event::FinishCell { .. }
            | Event::CancelCell {}
            | Event::DropCard { .. }
            | Event::MoreCards { .. }
            | Event::DeleteRow { .. }
            | Event::Refresh {}
            | Event::Confirmed {
                question: Question::DeleteRow,
            } => Session::Rows,
            Event::OpenRow { .. }
            | Event::NewRow {}
            | Event::SetValue { .. }
            | Event::SetTyped { .. }
            | Event::AddEntry { .. }
            | Event::MoveEntry { .. }
            | Event::RemoveEntry { .. }
            | Event::SavePanel {}
            | Event::ClosePanel {}
            | Event::ReloadPanel {}
            | Event::DeletePanelRow {}
            | Event::Confirmed {
                question: Question::Discard,
            } => Session::Panel,
            _ => Session::Views,
        };
        let retry = matches!(event, Event::RetrySave {});
        let (reload, event) = match (session, event) {
            (
                Session::Views,
                Event::Answered {
                    number,
                    status,
                    body,
                },
            ) => (self.views.answered(number, status, body, &mut turn), None),
            (Session::Views, event) => (self.views.handle(event, &mut turn), None),
            (_, event) => (Reload::No, Some(event)),
        };
        let Some(view) = self.views.current(&self.config.resolved) else {
            return;
        };
        self.rows.reload(reload, &view, &mut turn);
        if retry {
            self.rows.retry(&view, &mut turn);
        }
        if let Some(event) = event {
            if session == Session::Panel {
                self.panel.handle(event, &mut self.rows, &view, &mut turn);
            } else {
                self.rows.handle(event, &view, &mut turn);
            }
        }
        if let Some(news) = self.rows.take_news() {
            self.panel.hear(news, &self.config);
        }
        self.rows.settle(&view, self.panel.saving_row(), &mut turn);
        self.panel.settle(&self.rows, &mut turn);
        // The type changed under a save: what was typed stays, in the form of the new type.
        if let Some(resolved) = self.out.new_type.take()
            && let Ok(resolved) = from_json::<ResolvedType>(resolved)
        {
            self.config.resolved = resolved;
            self.panel.retype(&self.config);
        }
    }
}

/// Reads JSON text as `T`. Going through [`Value`] keeps one reader per type in the WebAssembly,
/// because answers arrive as values too.
fn read<T: DeserializeOwned>(text: &str) -> Result<T, serde_json::Error> {
    from_json(serde_json::from_str(text)?)
}

/// The condition a filter dialog's draft stands for, as JSON: `{"ok":true,"condition":...}` with
/// `null` for an empty draft, or `{"ok":false,"reason":...}` with a sentence to show beside the
/// dialog.
#[must_use]
pub fn filter_condition_text(kind: &str, draft: &str) -> String {
    let draft = read::<Value>(draft).and_then(|draft| read_tagged::<Draft, _>(draft, "kind"));
    let found = match (read::<ColumnKind>(kind), draft) {
        (Ok(kind), Ok(draft)) => condition(&kind, &draft),
        _ => Err(UNREADABLE_DRAFT.to_owned()),
    };
    // The condition is written as text, like everywhere else: turning it into a `Value` first
    // would need a second writer in the WebAssembly.
    match found.and_then(|found| serde_json::to_string(&found).map_err(|error| error.to_string())) {
        Ok(found) => format!(r#"{{"condition":{found},"ok":true}}"#),
        Err(reason) => json!({ "ok": false, "reason": reason }).to_string(),
    }
}

/// The first and last day of a relative date condition, both inclusive, as JSON
/// `{"first":...,"last":...}` written `YYYY-MM-DD`. Returns `null` for anything else.
#[must_use]
pub fn relative_days_text(condition: &str, today: &str) -> String {
    let Some(BoundValue::Date(today)) = parse_bound(today).filter(|_| bound_parses(today)) else {
        return "null".to_owned();
    };
    let bounds = match read::<Condition>(condition) {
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

    use super::{Outbox, Session, Table, filter_condition_text, relative_days_text};
    use crate::protocol::Request;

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

    fn handle(table: &mut Table, event: &Value) -> Value {
        serde_json::from_str(&table.handle_text(&event.to_string())).unwrap()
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
    }

    #[test]
    fn an_answer_is_used_once() {
        let mut table = table();
        let update = handle(
            &mut table,
            &json!({ "event": "started", "remembered": null }),
        );
        assert_eq!(
            update["effects"],
            json!([{
                "effect": "send", "number": 1, "request": { "request": "load_views" },
                "keepalive": false
            }])
        );
        assert_eq!(update["screen"]["views"]["state"], "loading");

        // A number never sent changes nothing.
        let answer = |number: u32, status: u16| {
            json!({
                "event": "answered", "number": number, "status": status,
                "body": {
                    "shared": [], "personal": [], "default_view": null, "views_version": 0
                }
            })
        };
        let nothing: Value = serde_json::from_str(NOTHING).unwrap();
        assert_eq!(handle(&mut table, &answer(9, 200)), nothing);

        let update = handle(&mut table, &answer(1, 200));
        assert_eq!(update["screen"]["views"]["state"], "ready");
        // The same number again changes nothing.
        assert_eq!(handle(&mut table, &answer(1, 503)), nothing);
    }

    #[test]
    fn a_request_remembers_the_session_that_asked() {
        let mut out = Outbox::default();
        let row = |id: u128| Request::GetRow {
            id: Uuid::from_u128(id),
        };
        assert_eq!(out.send(Session::Panel, row(4), false), 1);
        assert_eq!(out.send(Session::Rows, Request::LoadViews, false), 2);
        assert_eq!(out.send(Session::Panel, row(5), true), 3);
        assert_eq!(out.effects.len(), 3);
        // Answers may come in any order, and each is used once.
        assert_eq!(out.answered(3), Some(Session::Panel));
        assert_eq!(out.answered(2), Some(Session::Rows));
        assert_eq!(out.answered(1), Some(Session::Panel));
        assert_eq!(out.answered(1), None);
        assert_eq!(out.answered(4), None);
    }

    #[test]
    fn an_answer_without_a_body_is_still_used() {
        let mut table = table();
        handle(
            &mut table,
            &json!({ "event": "started", "remembered": null }),
        );
        let update = handle(
            &mut table,
            &json!({ "event": "answered", "number": 1, "status": 204 }),
        );
        assert_eq!(update["screen"]["views"]["state"], "failed");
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
